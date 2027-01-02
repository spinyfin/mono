//! Silence-based declaration questions and visible parking.

use super::*;

impl WorkerCompletionHandler {
    /// Completion must honor durable waits even when a restart emptied the registry.
    pub(super) fn active_completion_wait(
        &self,
        execution_id: &str,
    ) -> anyhow::Result<Option<crate::wait_registry::WaitRecord>> {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        if let Some(wait) = self.wait_registry.active(execution_id, now) {
            return Ok(Some(wait));
        }
        let waits = self.work_db.list_durable_waits_for_execution(execution_id)?;
        for wait in waits.into_iter().rev() {
            if wait.state != boss_work_db::DurableWaitState::Active {
                continue;
            }
            if wait.expires_at <= now {
                if let Err(err) = self.work_db.record_wait_expired_by_id(&wait.id, now) {
                    tracing::warn!(execution_id, ?err, "could not record durable wait expiry");
                }
                continue;
            }
            return Ok(Some(
                crate::wait_registry::WaitRecord::builder()
                    .reason(wait.reason)
                    .maybe_waiting_on(wait.waiting_on)
                    .declared_at_epoch(wait.declared_at)
                    .expires_at_epoch(wait.expires_at)
                    .granted_secs(wait.granted_secs)
                    .maybe_declared_after_seq(wait.declared_after_seq)
                    .wait_id(wait.id)
                    .durable_generation(wait.generation)
                    .build(),
            ));
        }
        Ok(None)
    }

    /// Automatic completion revalidates waits after all awaited PR verification.
    pub(super) async fn finalize_automatic_pr_transition(
        &self,
        execution_id: &str,
        pr_url: String,
        target: WorkerPrCompletionTarget,
        source: &'static str,
    ) -> StopOutcome {
        let eligible = || {
            self.pending_expired_wait(execution_id).is_ok_and(|wait| wait.is_none())
                && self
                    .active_completion_wait(execution_id)
                    .is_ok_and(|wait| wait.is_none())
        };
        self.finalize_pr_transition_guarded(execution_id, pr_url, target, source, Some(&eligible))
            .await
    }

    /// A wait is an answer that the run is unfinished, even after a PR push.
    /// Retain the declaration backstop so expiry is observed without another Stop.
    pub(super) fn hold_for_declared_wait(
        &self,
        execution: &crate::work::WorkExecution,
        bound_pr_url: Option<&str>,
    ) -> Option<StopOutcome> {
        let wait = match self.active_completion_wait(&execution.id) {
            Ok(wait) => wait,
            Err(err) => {
                tracing::error!(execution_id = %execution.id, ?err, "could not read durable completion waits");
                return Some(StopOutcome::DbError);
            }
        };
        if let Some(wait) = wait {
            // This is the machine-readable answer to our question. Start a
            // fresh silence window after it, with no unanswered-ask debt.
            // Only the declaration fingerprint's consecutive count resets:
            // `total_count` is the absolute cap and must survive a wait.
            self.stuck_asks.forget(&execution.id);
            self.run_done_silence_tracker.forget(&execution.id);
            self.nudge_breaker
                .reset_fingerprint_count(&execution.id, &format!("run_done_undeclared:{}", execution.id));
            self.probe_queuer
                .clear_pending_declaration_probes(&execution.id, "worker answered with a declared wait");
            // Keep the bounded wait observable even if no further Stop or
            // PR observation arrives. Before a PR is bound, expiry must
            // resume the produce-a-PR ladder, whose recheck needs no URL.
            let published = execution.kind != ExecutionKind::RevisionImplementation
                || self
                    .staged_pr_urls
                    .get_entry(&execution.id)
                    .is_some_and(|entry| entry.finalization_armed)
                || (self.verified_push_evidence_enabled()
                    && self.work_db.execution_has_verified_push(&execution.id).unwrap_or(false));
            let (probe_text, fingerprint, proceed_outcome) = match bound_pr_url {
                Some(_) if published => (
                    crate::run_done_backstop::PROBE_DECLARE_DONE.to_owned(),
                    format!("run_done_undeclared:{}", execution.id),
                    StopOutcome::AwaitingRunDoneDeclaration {
                        reason: "waiting for a declaration".to_owned(),
                    },
                ),
                Some(url) => (
                    probe_push_to_existing_pr(url),
                    format!("push_existing:{url}"),
                    StopOutcome::AwaitingInput,
                ),
                None => (
                    PROBE_NO_PR.to_owned(),
                    NO_PR_FINGERPRINT.to_owned(),
                    StopOutcome::AwaitingInput,
                ),
            };
            self.background_children_tracker.record_intent(
                &execution.id,
                BackgroundNudgeIntent {
                    probe_text: probe_text.to_owned(),
                    fingerprint,
                    bound_pr_url: bound_pr_url.map(str::to_owned),
                    proceed_outcome,
                    activity_watermark: self.background_activity_probe.activity_watermark(&execution.id),
                    hold: NudgeHold::WorkerWait,
                    recovery: false,
                },
            );
            return Some(StopOutcome::WorkerWaitPending {
                reason: wait.reason,
                expires_at_epoch: wait.expires_at_epoch,
            });
        }
        None
    }

    /// Run the run-done backstop for an execution whose Stop reached
    /// [`SatisfiedDeliverableOutcome::AwaitingDeclaration`]: the bound PR
    /// looks satisfied but the worker has not declared its run finished.
    ///
    /// See [`crate::run_done_backstop`] for the full argument. In short:
    /// hold quietly while the worker shows life or the silence horizon has
    /// not elapsed, then ask (bounded by the existing circuit breaker),
    /// then — when the ask goes unanswered and the breaker parks the run —
    /// stamp `run_undeclared_at` and file a distinct attention so the
    /// ending is legible as "we never found out" rather than as a success.
    ///
    /// A primary producer that recorded its bound PR closes into the normal
    /// review flow after unanswered asks. Other runs park for direction;
    /// an inherited PR alone is not evidence of a revision's contribution.
    pub(super) async fn await_run_done_declaration(
        &self,
        execution: &crate::work::WorkExecution,
        bound_pr_url: &str,
        at_stop: bool,
    ) -> StopOutcome {
        // A verified staged or bound PR is the progress the produce-a-PR
        // fingerprint exists to detect. Retire that cycle here — the
        // shared point Stop's staged arm and recheck's staged deferral
        // both reach — so a later quiet sweep cannot replay a stale
        // `no_pr` intent while we hold for a run_done declaration.
        self.retire_produce_pr_nudge(&execution.id);
        self.retire_pre_push_unpublished_nudge(&execution.id);
        if self.work_db.list_attention_items(&execution.id).is_ok_and(|items| {
            items
                .iter()
                .any(|item| item.kind == RUN_UNDECLARED_ATTENTION_KIND && item.status != "resolved")
        }) {
            self.background_children_tracker.forget(&execution.id);
            return StopOutcome::RunUndeclaredParked {
                reason: "run is awaiting human direction".to_owned(),
                waited_secs: 0,
            };
        }
        let declaration_fingerprint = format!("run_done_undeclared:{}", execution.id);
        // Preserve delivery state on repeated sweeps; parked runs above
        // need human direction rather than another recurring question.
        // Replace any non-declaration pre-push intent now that the bound PR
        // deliverable is satisfied and only a terminal declaration is owed.
        if self
            .background_children_tracker
            .intent(&execution.id)
            .is_none_or(|intent| self.verified_push_evidence_enabled() && intent.fingerprint != declaration_fingerprint)
        {
            // Binding a PR removes the produce-a-PR intent. Retain this question
            // even during the initial silence window: an idle prompt emits no
            // further Stop to advance the ladder.
            self.background_children_tracker.record_intent(
                &execution.id,
                BackgroundNudgeIntent {
                    probe_text: crate::run_done_backstop::PROBE_DECLARE_DONE.to_owned(),
                    fingerprint: declaration_fingerprint,
                    bound_pr_url: Some(bound_pr_url.to_owned()),
                    proceed_outcome: StopOutcome::AwaitingRunDoneDeclaration {
                        reason: "waiting for a declaration".to_owned(),
                    },
                    activity_watermark: self.background_activity_probe.activity_watermark(&execution.id),
                    hold: NudgeHold::Debounced,
                    recovery: false,
                },
            );
        }
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        if let Some(reason) = self.awaiting_project_plan_decision_reason(execution) {
            self.stuck_asks.forget(&execution.id);
            self.run_done_silence_tracker.forget(&execution.id);
            self.probe_queuer
                .clear_pending_declaration_probes(&execution.id, "awaiting project-plan decision");
            tracing::info!(
                execution_id = %execution.id,
                bound_pr_url,
                %reason,
                "run_done backstop: holding quietly while design worker awaits a project-plan review \
                 or owner decision",
            );
            return StopOutcome::EscalationPending { reason };
        }
        if let Some(outcome) = self.hold_for_declared_wait(execution, Some(bound_pr_url)) {
            return outcome;
        }
        // An unresolved worker signal already says why the run is not
        // finishing, so asking would only be suppressed again on every pass.
        if self
            .feature_flags
            .is_enabled(boss_feature_flags::HONOR_BLOCKED_DECLARATIONS_FLAG)
        {
            if let Some(outcome) = self.settle_worker_signal(execution, at_stop).await {
                return outcome;
            }
            if let Some(reason) = self.unresolved_worker_signal_reason(execution) {
                self.stuck_asks.forget(&execution.id);
                self.run_done_silence_tracker.forget(&execution.id);
                self.probe_queuer
                    .clear_pending_declaration_probes(&execution.id, "awaiting a worker signal");
                return StopOutcome::EscalationPending { reason };
            }
        }
        // A human may resolve the attention without a declaration. The
        // stamp and the declaration-ask consecutive count must not keep
        // the next Ask at the breaker cap, or the run re-parks without
        // asking.
        if self.work_db.execution_run_undeclared(&execution.id).unwrap_or(false) {
            if let Err(err) = self.work_db.clear_execution_run_undeclared(&execution.id) {
                tracing::warn!(
                    execution_id = %execution.id,
                    ?err,
                    "run_done backstop: failed to clear run_undeclared_at after the park was lifted"
                );
            }
            self.nudge_breaker
                .reset_fingerprint_count(&execution.id, &format!("run_done_undeclared:{}", execution.id));
        }
        let activity = self
            .live_worker_states
            .as_ref()
            .and_then(|states| states.declaration_activity_for_run(&execution.id));
        let at_turn_boundary = activity.as_ref().map_or(at_stop, |activity| activity.at_turn_boundary);
        let last_activity_epoch = activity
            .as_ref()
            .and_then(|activity| activity.last_activity_at.as_deref())
            .and_then(boss_engine_utils::iso8601::parse_iso8601_to_epoch);
        let descendant_count = self
            .background_activity_probe
            .live_delegated_descendant_count(&execution.id)
            .unwrap_or_else(|reason| {
                tracing::debug!(
                    execution_id = %execution.id,
                    %reason,
                    "run_done backstop: background-child probe indeterminate — treating as no live \
                     descendants"
                );
                0
            });
        let decision = crate::run_done_backstop::decide(
            &self.run_done_silence_tracker,
            &execution.id,
            &execution.kind,
            crate::run_done_backstop::BackstopActivity {
                descendant_count,
                last_activity_epoch,
                at_turn_boundary,
                tool_in_flight: activity.as_ref().is_some_and(|activity| activity.tool_in_flight),
            },
            now,
        );
        // The Stop-and-tool hold below has no bound of its own. Once the
        // driver has been silent past the stuck-run bound, ask without the
        // boundary rather than hold forever (see `crate::run_done_stuck`).
        if matches!(
            decision,
            crate::run_done_backstop::BackstopDecision::HoldingUntilStop
                | crate::run_done_backstop::BackstopDecision::HoldingWorkerActive { .. }
        ) && let Some(activity_at) = last_activity_epoch
            && let Some(silent_secs) = self.stuck_run_silence_secs(
                last_activity_epoch,
                now,
                activity.as_ref().is_some_and(|activity| activity.tool_in_flight),
            )
        {
            // A boundary-only question still queued cannot be delivered
            // without the boundary; hand its strike back before re-asking.
            if self.probe_queuer.clear_pending_turn_boundary_probes(
                &execution.id,
                "the driver reported no turn boundary; asking without one instead",
            ) {
                self.nudge_breaker.revert_undelivered(&execution.id);
            }
            return self
                .ask_stuck_run_without_boundary(execution, bound_pr_url, silent_secs, activity_at)
                .await;
        }
        self.stuck_asks.forget(&execution.id);
        match decision {
            crate::run_done_backstop::BackstopDecision::HoldingUntilStop => {
                self.drop_undelivered_declaration_ask(
                    &execution.id,
                    "worker resumed before the completion question could be delivered",
                );
                StopOutcome::AwaitingRunDoneDeclaration {
                    reason: "waiting for the worker's next Stop before asking for a declaration".to_owned(),
                }
            }
            crate::run_done_backstop::BackstopDecision::HoldingWorkerActive { descendant_count } => {
                self.drop_undelivered_declaration_ask(
                    &execution.id,
                    "worker activity resumed before the completion question could be delivered",
                );
                tracing::info!(
                    execution_id = %execution.id,
                    bound_pr_url,
                    descendant_count,
                    "run_done backstop: no declaration yet, but the worker's process tree still has \
                     live descendants — it is working, not stalled. Holding quietly (no probe, no \
                     breaker, no finalize)",
                );
                StopOutcome::AwaitingRunDoneDeclaration {
                    reason: format!("worker has {descendant_count} live background child process(es)"),
                }
            }
            crate::run_done_backstop::BackstopDecision::HoldingWithinHorizon {
                waited_secs,
                horizon_secs,
            } => {
                tracing::debug!(
                    execution_id = %execution.id,
                    bound_pr_url,
                    waited_secs,
                    horizon_secs,
                    kind = %execution.kind,
                    "run_done backstop: no declaration yet and no sign of activity, but within the \
                     silence horizon — holding quietly",
                );
                StopOutcome::AwaitingRunDoneDeclaration {
                    reason: format!("silent for {waited_secs}s of a {horizon_secs}s declaration horizon"),
                }
            }
            crate::run_done_backstop::BackstopDecision::Ask {
                waited_secs,
                horizon_secs,
            } => {
                if !self.probe_queuer.can_queue_turn_boundary_probe(&execution.id) {
                    self.probe_queuer.retry_pending_turn_boundary_probe(&execution.id);
                    let reason = if self.probe_queuer.has_pending_turn_boundary_probe(&execution.id) {
                        tracing::debug!(
                            execution_id = %execution.id,
                            bound_pr_url,
                            waited_secs,
                            horizon_secs,
                            kind = %execution.kind,
                            "run_done backstop: previous declaration question still awaiting delivery"
                        );
                        "previous declaration question still awaiting delivery".to_owned()
                    } else {
                        tracing::debug!(
                            execution_id = %execution.id,
                            bound_pr_url,
                            waited_secs,
                            horizon_secs,
                            kind = %execution.kind,
                            "run_done backstop: silence horizon elapsed, but this pass cannot queue \
                             a declaration question"
                        );
                        "waiting for a turn boundary before asking for a declaration".to_owned()
                    };
                    return StopOutcome::AwaitingRunDoneDeclaration { reason };
                }
                tracing::warn!(
                    execution_id = %execution.id,
                    bound_pr_url,
                    waited_secs,
                    horizon_secs,
                    kind = %execution.kind,
                    "run_done backstop: silence horizon elapsed with no `boss propose done` \
                     declaration and no sign of worker activity — asking the worker whether it is \
                     finished",
                );
                // The fingerprint is keyed on the *question*, not on any PR
                // state, so the breaker counts "asks that changed nothing"
                // — which is exactly the unproductive thing here. Keying it
                // on the PR URL (as the push-to-existing nudge does) would
                // collide with that nudge's own fingerprint and let one
                // path's asks consume the other's cap.
                let outcome = self
                    .nudge_or_park(
                        execution,
                        crate::run_done_backstop::PROBE_DECLARE_DONE,
                        &format!("run_done_undeclared:{}", execution.id),
                        Some(bound_pr_url),
                        StopOutcome::AwaitingRunDoneDeclaration {
                            reason: format!("asked for a declaration after {waited_secs}s of silence"),
                        },
                    )
                    .await;
                match outcome {
                    StopOutcome::NudgeBreakerParked { reason } => {
                        let explanation = format!(
                            "The engine asked the worker to run `boss propose done` and got no declaration back \
                             before the auto-nudge breaker tripped ({reason})."
                        );
                        self.record_run_undeclared_park(
                            execution,
                            UndeclaredPark {
                                bound_pr_url,
                                waited_secs,
                                title: "Run parked without declaring itself done",
                                explanation: &explanation,
                            },
                        )
                        .await;
                        StopOutcome::RunUndeclaredParked { reason, waited_secs }
                    }
                    other => other,
                }
            }
        }
    }

    /// Drop a completion question that never reached the pane, and hand its
    /// strike back. A question already written stays in flight.
    fn drop_undelivered_declaration_ask(&self, execution_id: &str, reason: &str) {
        if self.probe_queuer.clear_pending_declaration_probes(execution_id, reason) {
            self.nudge_breaker.revert_undelivered(execution_id);
        }
    }

    /// Hand a recorded primary PR to review; otherwise keep the lease and
    /// pane attached and make the missing answer visible.
    pub(super) async fn park_undeclared_run(&self, execution: &crate::work::WorkExecution, count: u32) -> StopOutcome {
        if let Some(outcome) = self.close_recorded_pr_after_unanswered_asks(execution, count).await {
            return outcome;
        }
        let reason = format!("Run has not declared completion after {count} asks; awaiting human direction");
        if let Err(err) = self.work_db.set_execution_awaiting_human(&execution.id, true) {
            tracing::error!(execution_id = %execution.id, ?err, "run_done backstop: could not park execution");
            return StopOutcome::DbError;
        }
        self.publisher
            .publish(
                &execution.id,
                &execution.work_item_id,
                "waiting_human",
                "run_undeclared_parked",
            )
            .await;
        StopOutcome::NudgeBreakerParked { reason }
    }

    /// Stamp and surface a park that happened because a run never declared
    /// itself done.
    ///
    /// Two records, because the requirement is that this ending be
    /// distinguishable from a declared one *both* in stored state and to a
    /// human looking at the row:
    ///
    /// - `work_executions.run_undeclared_at` — the durable, queryable half.
    ///   A declared run has `run_done_declared_at`/`run_done_outcome` set
    ///   and this NULL; a backstopped run the reverse. A late declaration
    ///   clears this stamp and resolves the matching attention item. Neither
    ///   is inferred from the absence of the other.
    /// - a [`RUN_UNDECLARED_ATTENTION_KIND`] attention — the human half,
    ///   specific to a missing completion declaration rather than a worker
    ///   failure.
    ///
    /// Both are best-effort: a failure here must not turn a park into an
    /// unhandled error, but it is logged loudly, because a park whose
    /// provenance was not recorded is exactly the silent ending this
    /// design exists to eliminate.
    pub(super) async fn record_run_undeclared_park(
        &self,
        execution: &crate::work::WorkExecution,
        park: UndeclaredPark<'_>,
    ) {
        let UndeclaredPark {
            bound_pr_url,
            waited_secs,
            title,
            explanation,
        } = park;
        RUN_DONE_BACKSTOP_PARKED.inc(&self.metrics);
        if let Err(err) = self.work_db.mark_execution_run_undeclared(&execution.id) {
            tracing::error!(
                execution_id = %execution.id,
                ?err,
                "run_done backstop: failed to stamp run_undeclared_at — this park will be \
                 indistinguishable in stored state from a declared completion",
            );
        }
        let already_filed = self
            .work_db
            .list_attention_items(&execution.id)
            .map(|items| {
                items
                    .iter()
                    .any(|i| i.kind == RUN_UNDECLARED_ATTENTION_KIND && i.status != "resolved")
            })
            .unwrap_or(false);
        if already_filed {
            return;
        }
        let body = format!(
            "This run is parked without the worker declaring it finished.\n\n\
             - execution: `{execution_id}`\n\
             - work item: `{work_item_id}`\n\
             - bound PR: {bound_pr_url}\n\
             - silent for: {waited_secs}s before the engine asked\n\n\
             {explanation}\n\n\
             **This is NOT a completion.** The run is parked, not `completed`, precisely because \
             nobody established that it finished: the bound PR's state cannot answer that question \
             for a run dispatched into an already-open PR, and the engine no longer pretends \
             otherwise. Decide what actually happened — read the transcript, check whether the PR \
             carries this run's work — and either re-dispatch or close it by hand.",
            execution_id = execution.id,
            work_item_id = execution.work_item_id,
        );
        if let Err(err) = self
            .file_execution_attention(execution, RUN_UNDECLARED_ATTENTION_KIND, title, body)
            .await
        {
            tracing::warn!(
                execution_id = %execution.id,
                ?err,
                "run_done backstop: failed to file the undeclared-run attention item (non-fatal)",
            );
        }
    }
}

/// What [`WorkerCompletionHandler::record_run_undeclared_park`] tells the
/// human: the attention title and the sentence saying how the engine got
/// here, which differs between unanswered Stop-boundary asks and a driver
/// that never reported a boundary at all.
pub(super) struct UndeclaredPark<'a> {
    pub(super) bound_pr_url: &'a str,
    pub(super) waited_secs: i64,
    pub(super) title: &'a str,
    pub(super) explanation: &'a str,
}
