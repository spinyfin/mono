//! A worker signal holds an idle run's slot for a bounded time only.
//!
//! `boss propose blocked` does not end a run: the worker may carry on. Once its
//! turn ends with the blocker still open, though, nothing else will move the
//! run, so it is recorded as blocked. An attention-only escalation holds the
//! slot longer, for its acknowledgement, and then ends the same way.

use super::*;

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
        // The hold starts when the oldest open signal was raised: a durable
        // stamp, so an engine restart does not restart the limit.
        let raised_at = items
            .iter()
            .filter(|item| {
                (item.kind == worker_escalation::WORKER_BLOCKED_ATTENTION_KIND
                    || item.kind == worker_escalation::WORKER_ESCALATION_ATTENTION_KIND)
                    && item.status != "resolved"
            })
            .filter_map(|item| item.created_at.parse::<i64>().ok())
            .min()?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        // A `propose blocked` that the worker later got past must not beat the
        // Stop finalizer to the punch. Recheck still enforces the hold limit.
        if at_stop && self.stop_would_accept_primary_delivery(execution) {
            tracing::info!(
                execution_id = %execution.id,
                "signal hold: Stop has delivery evidence the PR finalizer would accept; not settling as blocked"
            );
            return None;
        }
        // Anything else that owns the run's next step also restarts the clock.
        if self.hold_registry.get(&execution.id).is_some()
            || !matches!(self.work_db.execution_run_done_outcome(&execution.id), Ok(None))
            || !matches!(self.active_completion_wait(&execution.id), Ok(None))
            || self.awaiting_project_plan_decision_reason(execution).is_some()
        {
            if let Err(err) = self.work_db.note_signal_hold_interrupted(&execution.id, now) {
                tracing::warn!(execution_id = %execution.id, ?err, "signal hold: could not restart the limit");
            }
            return None;
        }

        let activity = self
            .live_worker_states
            .as_ref()
            .and_then(|states| states.declaration_activity_for_run(&execution.id));
        let last_activity_epoch = activity
            .as_ref()
            .and_then(|activity| activity.last_activity_at.as_deref())
            .and_then(boss_engine_utils::iso8601::parse_iso8601_to_epoch);
        // A tool in flight protects the run only while its driver is not stuck
        // silent; an unbalanced tool record must not hold the slot for ever.
        if activity.as_ref().is_some_and(|activity| activity.tool_in_flight)
            && crate::run_done_backstop::stuck_silence_secs(last_activity_epoch, now).is_none()
        {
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
        let interrupted_at = match self.work_db.signal_hold_interrupted_at(&execution.id) {
            Ok(at) => at,
            Err(err) => {
                tracing::warn!(execution_id = %execution.id, ?err, "signal hold: restart stamp lookup failed");
                return None;
            }
        };
        let since = [interrupted_at, last_activity_epoch]
            .into_iter()
            .flatten()
            .fold(raised_at, i64::max);
        let waited_secs = (now - since).max(0);
        (waited_secs >= self.worker_signal_hold_limit_secs).then(|| {
            format!(
                "a worker {} went unanswered while the run sat quiet for {} minutes",
                if blocker { "blocker" } else { "escalation" },
                waited_secs / 60
            )
        })
    }

    /// Delivery the Stop PR finalizer would itself accept for a primary run:
    /// an applied `pr_created` proposal, or a branch-verified PR this run
    /// published. Revisions — including unverified merge-queue repairs — keep
    /// their own contribution and queue-CI gates; a staged parent URL is not
    /// this evidence.
    fn stop_would_accept_primary_delivery(&self, execution: &crate::work::WorkExecution) -> bool {
        if matches!(
            execution.kind,
            ExecutionKind::RevisionImplementation | ExecutionKind::ConflictResolution | ExecutionKind::CiRemediation
        ) {
            return false;
        }
        if self.feature_flags.worker_terminal_policy().pr_created
            && self
                .applied_pr_created_report(execution)
                .ok()
                .and_then(|(url, _)| url)
                .is_some()
        {
            return true;
        }
        self.staged_pr_urls.get_entry(&execution.id).is_some_and(|entry| {
            entry.branch_verified
                && entry.finalization_armed
                && (!self.feature_flags.worker_terminal_policy().proposal_only_pr_reports
                    || entry.origin_for(&entry.pr_url) == crate::pr_url_capture::StagedPrUrlOrigin::Hook)
        })
    }
}
