//! Ends a run whose completion report was refused at the submission limit.
//!
//! The refusal is loop protection, but on its own it strands the run: every
//! form of `propose done` shares the limit, so the worker has no way left to
//! finish, and a refused report leaves none of the state the other backstops
//! look for. A worker that then files `propose blocked` makes it worse. That
//! signal deliberately suppresses the Stop, nudge, owed-nudge and stuck-run
//! paths for as long as it is unresolved.
//!
//! So the engine finishes the run itself, from the durable record the refusal
//! wrote (`boss_work_db::run_report_limit`):
//!
//! 1. It submits the worker's own last report under the usual acceptance rules
//!    and finalizes it. This is the deliverable check: an accepted report ends
//!    the run exactly as if the worker's had not been refused.
//! 2. If those rules reject the report, or it named no decision to make, it
//!    ends the run as blocked with a question to the repo owner.
//! 3. If the check stays inconclusive (GitHub unreachable, a database error)
//!    for [`REPORT_LIMIT_DEADLINE_SECS`], it does step 2 anyway.
//!
//! [`WorkerCompletionHandler::settle_run_at_report_limit`] runs right after the
//! refusal is delivered, and again on every pending-finalize sweep until the
//! run has ended, so it needs nothing further from the worker and survives an
//! engine restart. Every step is idempotent.

use super::*;
use boss_protocol::{
    ChoiceDisposition, OperatorAnswerType, OperatorChoiceOption, OperatorQuestion, ProposalKind, ProposalState,
    RunDoneOutcome, RunDoneProposalPayload,
};
use boss_work_db::{RunReportLimit, RunReportLimitResolution, SubmitWorkerProposalInput};

/// How long after the refusal the engine keeps trying to accept the report
/// before it ends the run as blocked. With the 30-second sweep, a run at the
/// limit therefore ends within about six minutes at worst.
pub const REPORT_LIMIT_DEADLINE_SECS: i64 = 5 * 60;

/// Result of one [`WorkerCompletionHandler::settle_run_at_report_limit`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportLimitOutcome {
    /// No refused report is waiting, or the feature flag is off.
    NothingPending,
    /// The run waits for a plan decision or is on hold; its
    /// deadline moves along with the wait.
    Waiting,
    /// The run has ended.
    Ended,
    /// The run is still live; the next sweep tries again.
    StillPending,
}

/// What came of filing one report on the run's behalf.
enum Filed {
    Accepted,
    Refused(String),
    /// The check could not be completed now and may succeed later.
    Inconclusive(String),
}

impl WorkerCompletionHandler {
    /// Whether the engine ends runs refused at the limit, or leaves them live.
    pub(super) fn settles_runs_at_report_limit(&self) -> bool {
        self.feature_flags
            .is_enabled(boss_feature_flags::RUN_REPORT_LIMIT_RESOLUTION_FLAG)
    }

    /// Bring a run whose completion report was refused at the limit to an end.
    /// See the module documentation. Must not be called while holding the
    /// run's boundary lock.
    pub async fn settle_run_at_report_limit(&self, execution_id: &str) -> ReportLimitOutcome {
        if !self.settles_runs_at_report_limit() {
            return ReportLimitOutcome::NothingPending;
        }
        match on_heap(|| self.try_settle_run_at_report_limit(execution_id)).await {
            Ok(outcome) => {
                tracing::info!(
                    execution_id,
                    ?outcome,
                    "run at the report limit: settle attempt finished"
                );
                outcome
            }
            Err(err) => {
                tracing::error!(
                    execution_id,
                    ?err,
                    "run at the report limit: settle attempt failed; the sweep retries"
                );
                ReportLimitOutcome::StillPending
            }
        }
    }

    /// Settle every run refused at or before `refused_at_or_before` (epoch
    /// seconds). Returns `(ended, still pending)`.
    pub(super) async fn sweep_runs_at_report_limit(&self, refused_at_or_before: i64) -> (usize, usize) {
        if !self.settles_runs_at_report_limit() {
            return (0, 0);
        }
        let ids = match self
            .work_db
            .executions_with_pending_run_report_limit(refused_at_or_before)
        {
            Ok(ids) => ids,
            Err(err) => {
                tracing::warn!(?err, "run at the report limit: pending query failed");
                return (0, 0);
            }
        };
        let (mut ended, mut still_pending) = (0, 0);
        for execution_id in ids {
            match self.settle_run_at_report_limit(&execution_id).await {
                ReportLimitOutcome::Ended => ended += 1,
                ReportLimitOutcome::Waiting | ReportLimitOutcome::StillPending => still_pending += 1,
                ReportLimitOutcome::NothingPending => {}
            }
        }
        (ended, still_pending)
    }

    async fn try_settle_run_at_report_limit(&self, execution_id: &str) -> anyhow::Result<ReportLimitOutcome> {
        let Some(limit) = self.work_db.pending_run_report_limit(execution_id)? else {
            return Ok(ReportLimitOutcome::NothingPending);
        };
        let execution = self.work_db.get_execution(execution_id)?;
        if self.close_limit_if_run_ended(execution_id)? {
            return Ok(ReportLimitOutcome::Ended);
        }
        // Either wait can still send the run back for more work, which starts
        // its allowance again; ending it now would throw that work away.
        if self.hold_registry.get(execution_id).is_some()
            || self.awaiting_project_plan_decision_reason(&execution).is_some()
        {
            self.work_db.defer_run_report_limit(execution_id)?;
            return Ok(ReportLimitOutcome::Waiting);
        }

        let expired = boss_engine_utils::epoch_time::now_epoch_secs().saturating_sub(limit.refused_at)
            >= REPORT_LIMIT_DEADLINE_SECS;
        let reason = match on_heap(|| self.accept_refused_report(&limit)).await {
            Filed::Accepted => {
                if self.close_limit_if_run_ended(execution_id)? {
                    return Ok(ReportLimitOutcome::Ended);
                }
                "The report was accepted, but the engine could not finish closing the run.".to_owned()
            }
            Filed::Inconclusive(reason) => reason,
            Filed::Refused(reason) => {
                return on_heap(|| self.end_run_with_owner_question(&execution, &limit, &reason)).await;
            }
        };
        if !expired {
            return Ok(ReportLimitOutcome::StillPending);
        }
        on_heap(|| self.end_run_with_owner_question(&execution, &limit, &reason)).await
    }

    /// Whether the run is over. If it is, its limit record is closed.
    fn close_limit_if_run_ended(&self, execution_id: &str) -> anyhow::Result<bool> {
        if self.work_db.get_execution(execution_id)?.status.is_live() {
            return Ok(false);
        }
        self.work_db
            .close_run_report_limit(execution_id, RunReportLimitResolution::RunEnded)?;
        Ok(true)
    }

    /// Step 1: file the worker's own report and finalize it if it is accepted.
    async fn accept_refused_report(&self, limit: &RunReportLimit) -> Filed {
        let Some(report) = limit.report() else {
            return Filed::Refused("The worker's last report could not be read.".to_owned());
        };
        if report.outcome == RunDoneOutcome::Blocked && report.question.is_none() {
            return Filed::Refused("The worker reported that it was blocked and asked no question.".to_owned());
        }
        if let Some(reason) = self.delivered_without_pr_report_refusal(&limit.execution_id, report.outcome) {
            return Filed::Refused(reason);
        }
        let filed = on_heap(|| self.file_report_at_limit(limit, &limit.payload_json, "report")).await;
        if matches!(filed, Filed::Accepted) {
            let outcome = self
                .finalize_declared_run_done(&limit.execution_id, report.outcome)
                .await;
            tracing::info!(execution_id = %limit.execution_id, ?outcome, "run at the report limit: finalized the refused report");
        }
        filed
    }

    /// Submit `payload_json` for the run, past the caps but under every other
    /// acceptance rule. `role` keeps the two reports the engine can file apart;
    /// a repeated call replays the first one.
    async fn file_report_at_limit(&self, limit: &RunReportLimit, payload_json: &str, role: &str) -> Filed {
        let ci = match &self.queue_ci_job_verifier {
            Some(jobs) => {
                self.work_db
                    .prepare_queue_ci_success(
                        &limit.execution_id,
                        payload_json,
                        &boss_github::gh_runner::CommandGhRunner,
                        jobs.as_ref(),
                        self.feature_flags
                            .is_enabled(boss_feature_flags::QUEUE_CI_UNKEYED_JOB_RESOLUTION_FLAG),
                    )
                    .await
            }
            None => Ok(None),
        };
        let ci = ci.map_err(|err| format!("{err:#}"));
        let submitted = self.work_db.submit_worker_proposal_with_verified_ci(
            SubmitWorkerProposalInput {
                execution_id: &limit.execution_id,
                work_item_id: &limit.work_item_id,
                kind: ProposalKind::RunDone,
                payload_json,
                // The refusal time tells this refusal from an earlier one
                // that ended with the run being sent back for more work.
                idempotency_key: &format!("engine:report-limit:{role}:{}:{}", limit.execution_id, limit.refused_at),
            },
            None,
            // Only decides whether a question on an already-blocked item is an
            // orphaned worker's. This run is live and ends right after.
            &|_| false,
            boss_work_db::ProposalApplyFlags {
                engine_report_at_limit: true,
                ..crate::proposal_flags::proposal_apply_flags(&self.feature_flags)
            },
            ci.as_ref().map(Option::as_ref).map_err(String::as_str),
        );
        match (submitted, ci) {
            (Err(err), _) => Filed::Inconclusive(format!("The report could not be recorded: {err:#}")),
            (Ok(Ok(submission)), ci) if submission.proposal.state == ProposalState::Rejected => {
                let reason = submission
                    .proposal
                    .decision_reason
                    .unwrap_or_else(|| "The report was rejected without a reason.".to_owned());
                match ci {
                    Err(_) => Filed::Inconclusive(reason),
                    Ok(_) => Filed::Refused(reason),
                }
            }
            (Ok(Ok(_)), _) => Filed::Accepted,
            (Ok(Err(refusal)), _) => Filed::Refused(refusal.message),
        }
    }

    /// Step 2: end the run as blocked with a question to the repo owner. The
    /// ordinary blocked declaration is tried first. Acceptance rules that
    /// refuse it too must not keep the run alive, so the run is then ended
    /// directly, still with the question.
    async fn end_run_with_owner_question(
        &self,
        execution: &crate::work::WorkExecution,
        limit: &RunReportLimit,
        reason: &str,
    ) -> anyhow::Result<ReportLimitOutcome> {
        let summary = "The run reached its limit of completion reports, so the engine ended it.".to_owned();
        let question = self.report_limit_question(limit, reason);
        let mut payload_value = serde_json::to_value(RunDoneProposalPayload {
            outcome: RunDoneOutcome::Blocked,
            summary: summary.clone(),
            question: Some(question.clone()),
            queue_ci_evidence: None,
            superseded_by: None,
        })?;
        if execution.kind == ExecutionKind::Progression
            && let Some(obj) = payload_value.as_object_mut()
        {
            obj.insert(
                "criterion".to_owned(),
                serde_json::Value::String(
                    boss_protocol::ProgressionQuestionCriterion::HumanDecision
                        .as_str()
                        .to_owned(),
                ),
            );
        }
        let payload = serde_json::to_string(&payload_value)?;
        let filed = on_heap(|| self.file_report_at_limit(limit, &payload, "blocked")).await;
        if let Filed::Refused(why) | Filed::Inconclusive(why) = &filed {
            tracing::warn!(execution_id = %execution.id, why, "run at the report limit: blocked declaration refused; ending the run directly");
        } else {
            let outcome = self
                .finalize_declared_run_done(&execution.id, RunDoneOutcome::Blocked)
                .await;
            tracing::info!(execution_id = %execution.id, ?outcome, "run at the report limit: ended as blocked");
        }
        if self.close_limit_if_run_ended(&execution.id)? {
            return Ok(ReportLimitOutcome::Ended);
        }

        let detail = format!("{summary} {reason}");
        {
            let lock = self.boundary_lock(&execution.id);
            let _boundary = lock.lock().await;
            if self.close_limit_if_run_ended(&execution.id)? {
                return Ok(ReportLimitOutcome::Ended);
            }
            // A send-back that arrived meanwhile gave the run its reports back.
            if self.work_db.pending_run_report_limit(&execution.id)?.is_none() {
                return Ok(ReportLimitOutcome::NothingPending);
            }
            if execution.kind == ExecutionKind::Progression {
                self.finalize_progression_at_limit_with_question(execution, &detail, &question)
                    .await;
            } else {
                self.finalize_worker_failure_or_question(
                    execution,
                    &detail,
                    Some(&question),
                    WorkerFailureBasis::DeclaredBlocked,
                )
                .await;
            }
        }
        Ok(if self.close_limit_if_run_ended(&execution.id)? {
            ReportLimitOutcome::Ended
        } else {
            ReportLimitOutcome::StillPending
        })
    }

    async fn finalize_progression_at_limit_with_question(
        &self,
        execution: &crate::work::WorkExecution,
        detail: &str,
        question: &OperatorQuestion,
    ) {
        let workspace_path = execution.workspace_path.clone();
        let teardown = self.begin_teardown(&execution.id);
        match self
            .work_db
            .fail_progression_with_question_at_limit(&execution.id, detail, question)
        {
            Ok(Some(completion)) => {
                self.publisher.publish_attention_batch(&completion.attentions).await;
            }
            Ok(None) => tracing::debug!(
                execution_id = %execution.id,
                "progression report-limit finalise: execution already terminal; nothing to do",
            ),
            Err(err) => {
                tracing::error!(
                    execution_id = %execution.id,
                    ?err,
                    "failed to finalise progression execution at report limit with question",
                );
                return;
            }
        }
        self.finish_worker_teardown(
            &execution.id,
            &execution.work_item_id,
            None,
            workspace_path.as_deref().map(std::path::Path::new),
            "progression",
            teardown,
        )
        .await;
        self.publisher
            .publish(&execution.id, &execution.work_item_id, "failed", "progression_failed")
            .await;
        if let Ok(item) = self.work_db.get_work_item(&execution.work_item_id) {
            self.publisher
                .publish_work_item_changed(item.product_id(), &execution.work_item_id, "progression_failed")
                .await;
        }
    }

    pub(super) fn report_limit_question(&self, limit: &RunReportLimit, reason: &str) -> OperatorQuestion {
        let item = self.work_db.get_work_item(&limit.work_item_id).ok();
        let (title, can_set_aside) = match &item {
            Some(crate::work::WorkItem::Task(task) | crate::work::WorkItem::Chore(task)) => (
                task.name.as_str(),
                task.deleted_at.is_none() && !task.status.is_terminal(),
            ),
            Some(crate::work::WorkItem::Project(project)) => (project.name.as_str(), false),
            Some(crate::work::WorkItem::Product(product)) => (product.name.as_str(), false),
            None => ("this work", false),
        };
        let report = limit.report();
        let details = format!(
            "The worker's last report: {}\nWhy it was not accepted: {reason}",
            report.as_ref().map_or("unreadable", |report| report.summary.trim()),
        );
        report_limit_question_text(title, can_set_aside, &details)
    }
}

/// The question itself. Items that cannot be set aside or archived get a
/// yes/no with two paths the engine can take.
fn report_limit_question_text(title: &str, can_set_aside: bool, details: &str) -> OperatorQuestion {
    let context = format!(
        "The worker on \"{title}\" tried to report that it was finished too many times, and its last report could \
         not be accepted. The engine stopped the worker. Its work so far is kept."
    );
    let text = "How should this work go on?".to_owned();
    if can_set_aside {
        return OperatorQuestion {
            text,
            answer_type: OperatorAnswerType::multiple_choice(vec![
                OperatorChoiceOption::resume("Continue the work"),
                OperatorChoiceOption::new("Set it aside", ChoiceDisposition::Park),
                OperatorChoiceOption::new("Archive it", ChoiceDisposition::Archive),
            ]),
            explanation: format!(
                "Context:\n{context} \"Continue the work\" starts a new worker that picks up from there and fixes \
                 what stopped the report. \"Set it aside\" keeps the item and starts nothing until it is picked up \
                 again. \"Archive it\" closes the item without finishing it.\nRecommendation:\nI recommend \
                 \"Continue the work\" because the work so far is kept and usually needs only a small fix.\n\
                 Details:\n{details}"
            ),
        };
    }
    OperatorQuestion {
        text: "Should a new worker continue from the existing work?".to_owned(),
        answer_type: OperatorAnswerType::YesNo,
        explanation: format!(
            "Context:\n{context}\nYes:\nA new worker picks up the existing work and fixes what stopped the report. \
             This is usually a small amount of work.\nNo:\nA new worker starts again from the original request and \
             does not rely on the existing work. This takes about as long as the first attempt.\nRecommendation:\n\
             I recommend Yes because the work so far is kept and usually needs only a small fix.\nDetails:\n{details}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_questions_satisfy_the_owner_question_rules() {
        let details = "Why it was not accepted: run `boss propose pr-created --url <PR>` first";
        for can_set_aside in [true, false] {
            let question = report_limit_question_text("Tidy the board", can_set_aside, details);
            let payload = serde_json::json!({
                "outcome": "blocked",
                "summary": "The run ended at its limit.",
                "question": question,
            });
            boss_engine_proposal_validation::validate_payload(ProposalKind::RunDone, &payload)
                .unwrap_or_else(|error| panic!("{can_set_aside}: {error:?}"));
            question.validate_no_cli_instructions().unwrap();
        }
    }
}
