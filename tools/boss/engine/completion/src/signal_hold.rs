//! A worker signal holds an idle run's slot for a bounded time only.
//!
//! `boss propose blocked` does not end a run: the worker may carry on. Once its
//! turn ends with the blocker still open, though, nothing else will move the
//! run, so it is recorded as blocked. An attention-only escalation holds the
//! slot longer, for its acknowledgement, and then ends the same way.

use super::*;
use crate::build_wait_tracker::BuildWaitDecision;

/// How long a quiet run may be held for an unresolved worker signal.
pub(crate) const DEFAULT_WORKER_SIGNAL_HOLD_LIMIT_SECS: i64 = 30 * 60;

impl WorkerCompletionHandler {
    /// Record `execution` as blocked when its unresolved worker signal can no
    /// longer be waited on, releasing its slot with the workspace preserved.
    /// `None` leaves the run alone.
    pub(super) async fn settle_worker_signal(
        &self,
        execution: &crate::work::WorkExecution,
        at_stop: bool,
    ) -> Option<StopOutcome> {
        let why = self.due_worker_signal(execution, at_stop)?;
        let coordinator = self.feature_flags.is_enabled("background_coordinator");
        let owner = if coordinator {
            "the background coordinator"
        } else {
            "the repo owner"
        };
        let detail = format!(
            "Execution `{}` is blocked: {why}. It is for {owner} to act on. This attempt will not be \
             retried automatically.",
            execution.id
        );
        if !self
            .finalize_worker_failure_or_question_with_gatekeeper(
                execution,
                &detail,
                None,
                WorkerFailureBasis::DeclaredBlocked,
                coordinator,
            )
            .await
        {
            return Some(StopOutcome::DbError);
        }
        self.signal_hold_tracker.forget(&execution.id);
        self.spawn_blocked_queue_ci_audit(execution);
        Some(StopOutcome::RunDoneDeclaredWithoutDelivery { detail })
    }

    /// Why `execution`'s open worker signal is due to be acted on now.
    fn due_worker_signal(&self, execution: &crate::work::WorkExecution, at_stop: bool) -> Option<String> {
        if !self
            .feature_flags
            .is_enabled(boss_feature_flags::HONOR_BLOCKED_DECLARATIONS_FLAG)
            || !worker_owns_turn_loop(execution)
            || matches!(
                execution.kind,
                ExecutionKind::PrReviewGuide
                    | ExecutionKind::AnswerAgent
                    | ExecutionKind::AutomationTriage
                    | ExecutionKind::Progression
            )
        {
            return None;
        }
        let items = match self.work_db.list_attention_items(&execution.id) {
            Ok(items) => items,
            Err(err) => {
                tracing::warn!(execution_id = %execution.id, ?err, "signal hold: attention lookup failed");
                return None;
            }
        };
        let open = |kind: &str| items.iter().any(|item| item.kind == kind && item.status != "resolved");
        let blocker = open(worker_escalation::WORKER_BLOCKED_ATTENTION_KIND);
        // Anything else that owns the run's next step also restarts the clock.
        if (!blocker && !open(worker_escalation::WORKER_ESCALATION_ATTENTION_KIND))
            || self.hold_registry.get(&execution.id).is_some()
            || !matches!(self.work_db.execution_run_done_outcome(&execution.id), Ok(None))
            || !matches!(self.active_completion_wait(&execution.id), Ok(None))
            || self.awaiting_project_plan_decision_reason(execution).is_some()
        {
            self.signal_hold_tracker.forget(&execution.id);
            return None;
        }

        let activity = self
            .live_worker_states
            .as_ref()
            .and_then(|states| states.declaration_activity_for_run(&execution.id));
        if activity.as_ref().is_some_and(|activity| activity.tool_in_flight) {
            return None;
        }
        let at_turn_boundary = activity.as_ref().map_or(at_stop, |activity| activity.at_turn_boundary);
        let idle = at_turn_boundary
            && self
                .background_activity_probe
                .live_delegated_descendant_count(&execution.id)
                .unwrap_or(0)
                == 0;
        if blocker && idle {
            return Some(
                "the worker reported a blocker with `propose blocked` and ended its turn without \
                 resolving it"
                    .to_owned(),
            );
        }
        // The limit ignores live background processes and a missing turn
        // boundary: neither may hold the slot for ever.
        let last_activity_epoch = activity
            .as_ref()
            .and_then(|activity| activity.last_activity_at.as_deref())
            .and_then(boss_engine_utils::iso8601::parse_iso8601_to_epoch);
        let limit = self.worker_signal_hold_limit_secs;
        match self.signal_hold_tracker.record_since(
            &execution.id,
            boss_engine_utils::epoch_time::now_epoch_secs(),
            limit,
            last_activity_epoch,
        ) {
            BuildWaitDecision::Expired { waited_secs } => Some(format!(
                "a worker {} went unanswered while the run sat quiet for {} minutes",
                if blocker { "blocker" } else { "escalation" },
                waited_secs / 60
            )),
            BuildWaitDecision::Suppress { waited_secs } => {
                if waited_secs == 0 {
                    tracing::info!(
                        execution_id = %execution.id,
                        limit_secs = limit,
                        "signal hold: holding an idle run for an unresolved worker signal; it is recorded \
                         as blocked if still quiet and unanswered at the limit",
                    );
                }
                None
            }
        }
    }
}
