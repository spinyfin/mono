//! Release a primary PR producer after its completion questions go unanswered.

use super::*;

impl WorkerCompletionHandler {
    pub(super) fn undeclared_close_deferred() -> StopOutcome {
        StopOutcome::AwaitingRunDoneDeclaration {
            reason: "waiting for an idle worker before closing its recorded PR run".to_owned(),
        }
    }

    fn undeclared_close_eligible(
        &self,
        execution_id: &str,
        before: Option<&crate::live_worker_state::DeclarationActivity>,
    ) -> bool {
        self.live_worker_states
            .as_ref()
            .and_then(|states| states.declaration_activity_for_run(execution_id))
            .is_some_and(|activity| {
                activity.at_turn_boundary
                    && !activity.tool_in_flight
                    && before.is_some_and(|before| before.last_activity_at == activity.last_activity_at)
            })
            && self.hold_registry.get(execution_id).is_none()
            && self
                .wait_registry
                .active(execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
                .is_none()
            && self
                .work_db
                .get_execution(execution_id)
                .is_ok_and(|run| self.unresolved_worker_signal_reason(&run).is_none())
    }

    pub(super) async fn close_recorded_pr_after_unanswered_asks(
        &self,
        execution: &crate::work::WorkExecution,
        count: u32,
    ) -> Option<StopOutcome> {
        // A revision inherits its PR. Its mere existence cannot establish
        // that the revision contributed anything. Preserve its existing park.
        if !matches!(
            execution.kind,
            ExecutionKind::ChoreImplementation | ExecutionKind::TaskImplementation
        ) {
            return None;
        }
        let activity_before = self
            .live_worker_states
            .as_ref()
            .and_then(|states| states.declaration_activity_for_run(&execution.id));
        // Require this run's applied, association-verified PR declaration,
        // not merely a PR inherited from an earlier attempt.
        let (pr_url, _) = self.pr_created_from_proposal(execution).await;
        let pr_url = pr_url?;
        if self.resolve_bound_pr_url(execution).as_deref() != Some(pr_url.as_str()) {
            return None;
        }
        // Verification above can await external IO. Revalidate the turn
        // before the irreversible transition; unknown activity is not idle.
        let eligible = || self.undeclared_close_eligible(&execution.id, activity_before.as_ref());
        if !eligible() {
            return Some(Self::undeclared_close_deferred());
        }
        // Reuse PR completion's binding, contribution, review and teardown
        // guards. This never writes a synthetic run_done declaration.
        let outcome = Box::pin(self.finalize_pr_transition_guarded(
            &execution.id,
            pr_url.clone(),
            WorkerPrCompletionTarget::InReview,
            "run_undeclared_pr",
            Some(&eligible),
        ))
        .await;
        if matches!(
            outcome,
            StopOutcome::PrDetected { .. } | StopOutcome::ReviewerEnqueued { .. } | StopOutcome::PrMerged { .. }
        ) {
            if let Err(err) = self.work_db.mark_execution_run_undeclared(&execution.id) {
                tracing::error!(execution_id = %execution.id, ?err, "could not record missing declaration after closure");
            }
            let body = format!(
                "The worker recorded {pr_url}, then remained idle without running `boss propose done` \
                 after {count} completion questions. Boss closed the producing run and handed its PR \
                 to the normal review flow. The PR remains bound. This was an engine backstop, not a \
                 worker declaration of completion; review the published work before merging."
            );
            if let Err(err) = self
                .file_execution_attention(
                    execution,
                    RUN_UNDECLARED_ATTENTION_KIND,
                    "PR handed to review without a completion declaration",
                    body,
                )
                .await
            {
                tracing::warn!(execution_id = %execution.id, ?err, "could not surface undeclared PR closure");
            }
        }
        // Activity changes are retryable. A refused transition must instead
        // use the visible park, with its stamp and attention, rather than
        // silently restarting the unanswered-question ladder.
        if !matches!(
            outcome,
            StopOutcome::PrDetected { .. }
                | StopOutcome::ReviewerEnqueued { .. }
                | StopOutcome::PrMerged { .. }
                | StopOutcome::AwaitingRunDoneDeclaration { .. }
        ) && self
            .work_db
            .get_execution(&execution.id)
            .is_ok_and(|run| run.status.is_live())
        {
            return None;
        }
        Some(outcome)
    }
}
