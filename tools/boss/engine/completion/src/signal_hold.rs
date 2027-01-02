//! A worker signal holds an idle run's slot for a bounded time only.
//!
//! `boss propose blocked` does not end a run: the worker may carry on. Once its
//! turn ends with the blocker still open, though, nothing else will move the
//! run, so it is recorded as blocked — unless this primary run already has
//! delivery the PR finalizer would accept, in which case the leftover blocker
//! must not fail the run at Stop or on a later recheck. An attention-only
//! escalation holds the slot longer, for its acknowledgement, and then ends
//! the same way.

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
        let why = self.due_worker_signal(execution, at_stop).await?;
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
    async fn due_worker_signal(&self, execution: &crate::work::WorkExecution, at_stop: bool) -> Option<String> {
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
        let mut blocker = open(worker_escalation::WORKER_BLOCKED_ATTENTION_KIND);
        let escalation = open(worker_escalation::WORKER_ESCALATION_ATTENTION_KIND);
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        // Delivery can supersede only an earlier blocker. An escalation keeps
        // its own bounded hold even when the blocker no longer owns the run.
        if blocker {
            match self.primary_signal_delivery(execution).await {
                Some(true) => blocker = false,
                None => return None, // Association lookup failed; retry next pass.
                Some(false) => {}
            }
        }
        if !blocker && !escalation {
            return None;
        }
        // The hold starts when the oldest open signal was raised: a durable
        // stamp, so an engine restart does not restart the limit.
        let raised_at = items
            .iter()
            .filter(|item| {
                ((blocker && item.kind == worker_escalation::WORKER_BLOCKED_ATTENTION_KIND)
                    || item.kind == worker_escalation::WORKER_ESCALATION_ATTENTION_KIND)
                    && item.status != "resolved"
            })
            .filter_map(|item| item.created_at.parse::<i64>().ok())
            .min()?;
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

    /// Verify durable reports asynchronously, retaining only verified proposal
    /// ids for synchronous veto checks. A restart safely requires verification
    /// again; an undecided lookup must never become a permanent failure.
    async fn primary_signal_delivery(&self, execution: &crate::work::WorkExecution) -> Option<bool> {
        if self.stale_blocker_yields_to_primary_delivery(execution) {
            return Some(true);
        }
        let report = self.newer_primary_report(execution).ok()?;
        let Some(report) = report else { return Some(false) };
        let payload: PrCreatedProposalPayload = serde_json::from_str(&report.payload_json).ok()?;
        match self
            .check_pr_url_deliverable(execution, &payload.pr_url, "signal hold")
            .await
        {
            PrUrlDeliverable::Associated { .. } => {
                self.verified_signal_reports.lock().unwrap().insert(report.id);
                Some(true)
            }
            PrUrlDeliverable::Unassociated => Some(false),
            PrUrlDeliverable::Undecided => None,
        }
    }

    /// Only association-verified publication evidence (or an engine-verified
    /// commit push recorded after the latest blocker) may lift the sync veto.
    pub(super) fn stale_blocker_yields_to_primary_delivery(&self, execution: &crate::work::WorkExecution) -> bool {
        if !self
            .feature_flags
            .is_enabled(boss_feature_flags::HONOR_BLOCKED_DECLARATIONS_FLAG)
        {
            return false;
        }
        let Ok(latest_blocker) = self.latest_blocker_epoch(execution) else {
            return false;
        };
        if let Ok(Some(push)) = self.work_db.latest_verified_execution_push(&execution.id)
            && latest_blocker.is_none_or(|blocked_at| push.recorded_at > blocked_at)
        {
            return true;
        }
        if !Self::primary_delivery_kind(execution) {
            return false;
        }
        if let Some(entry) = self.staged_pr_urls.get_entry(&execution.id) {
            let published_at = entry.staged_epoch;
            if entry.branch_verified
                && entry.finalization_armed
                && latest_blocker.is_none_or(|blocked_at| published_at > blocked_at)
                && (!self.feature_flags.worker_terminal_policy().proposal_only_pr_reports
                    || entry.origin_for(&entry.pr_url) == crate::pr_url_capture::StagedPrUrlOrigin::Hook)
            {
                return true;
            }
        }
        self.newer_primary_report(execution)
            .ok()
            .flatten()
            .is_some_and(|report| self.verified_signal_reports.lock().unwrap().contains(&report.id))
    }

    fn latest_blocker_epoch(&self, execution: &crate::work::WorkExecution) -> anyhow::Result<Option<i64>> {
        let items = self.work_db.list_attention_items(&execution.id)?;
        let mut latest = None;
        for item in items
            .iter()
            .filter(|item| item.kind == worker_escalation::WORKER_BLOCKED_ATTENTION_KIND && item.status != "resolved")
        {
            let at = item.created_at.parse::<i64>()?;
            latest = Some(latest.map_or(at, |old: i64| old.max(at)));
        }
        for proposal in self
            .work_db
            .list_worker_proposals_for_execution(&execution.id, ProposalKind::Blocked)?
            .iter()
            .filter(|proposal| proposal.state == ProposalState::Applied)
        {
            let at = proposal.created_at.parse::<i64>()?;
            latest = Some(latest.map_or(at, |old: i64| old.max(at)));
        }
        Ok(latest)
    }

    fn newer_primary_report(
        &self,
        execution: &crate::work::WorkExecution,
    ) -> anyhow::Result<Option<boss_protocol::WorkerProposal>> {
        if !Self::primary_delivery_kind(execution) {
            return Ok(None);
        }
        let latest_blocker = self.latest_blocker_epoch(execution)?;
        let reports = self
            .work_db
            .list_worker_proposals_for_execution(&execution.id, ProposalKind::PrCreated)?;
        let report = reports
            .into_iter()
            .find(|report| report.state == ProposalState::Applied);
        match report {
            Some(report)
                if latest_blocker
                    .is_none_or(|at| report.created_at.parse::<i64>().is_ok_and(|published| published > at)) =>
            {
                Ok(Some(report))
            }
            _ => Ok(None),
        }
    }

    fn primary_delivery_kind(execution: &crate::work::WorkExecution) -> bool {
        !matches!(
            execution.kind,
            ExecutionKind::RevisionImplementation | ExecutionKind::ConflictResolution | ExecutionKind::CiRemediation
        )
    }
}
