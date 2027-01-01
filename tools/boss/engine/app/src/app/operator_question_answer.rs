//! Shared operator-question answer mutation used by the Mac frontend
//! handler and phone `BoardService.AnswerOwnerQuestion`.
//!
//! List and dismiss stay on the Mac handler. This module records the answer,
//! starts follow-on work, and publishes board invalidation.

use std::sync::Arc;
use std::time::Instant;

use boss_metrics::population_timing::elapsed_ms;
use boss_protocol::{OperatorAnswer, OperatorQuestionError, WorkItem};

use super::*;

/// Who is answering and the durable write to perform.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct OperatorQuestionAnswerRequest {
    pub server_state: Arc<ServerState>,
    pub work_db: Arc<WorkDb>,
    pub target_id: String,
    pub answer: OperatorAnswer,
    pub actor: &'static str,
    pub provenance: String,
    pub suppress_start: bool,
    pub request_id: String,
    pub recv_instant: Instant,
    pub session_id: String,
}

/// What answering did, for Mac events and the phone RPC.
pub(crate) struct OperatorQuestionAnswerResult {
    pub item: WorkItem,
    pub unchanged: bool,
    pub recorded_answer: OperatorAnswer,
    pub revision: u64,
}

/// Typed failure of [`answer_operator_question`]. Protocol errors keep the
/// Mac `OperatorQuestionError` shape so existing tests stay unchanged.
pub(crate) enum OperatorQuestionAnswerError {
    Protocol(OperatorQuestionError),
    Work(anyhow::Error),
    /// The CI provider could not run the check the owner approved re-running.
    CiRerunProvider(anyhow::Error),
}

/// Record an answer, start follow-on work, and publish the board invalidation.
pub(crate) async fn answer_operator_question(
    request: OperatorQuestionAnswerRequest,
) -> Result<OperatorQuestionAnswerResult, OperatorQuestionAnswerError> {
    let OperatorQuestionAnswerRequest {
        server_state,
        work_db,
        target_id,
        answer,
        actor,
        provenance,
        suppress_start,
        request_id,
        recv_instant,
        session_id,
    } = request;
    let recorded_answer = answer.clone();
    let open_plan_escalation = work_db
        .open_project_plan_escalation_for_target(&target_id)
        .ok()
        .flatten();
    let answered_yes_no = match &answer {
        OperatorAnswer::YesNo { value } => Some(*value),
        _ => None,
    };
    let escalation_decision = open_plan_escalation
        .as_ref()
        .and_then(|escalation| escalation.decision_for_answer(&answer));
    let mut ci_rerun_touched_work_item_ids: Vec<String> = Vec::new();
    if answered_yes_no == Some(true) {
        let open_target = match work_db.find_open_operator_question_for_answer(&target_id) {
            Ok(target) => target,
            Err(err) => return Err(OperatorQuestionAnswerError::Work(err)),
        };
        if let Some((open_question, open_task)) = open_target
            && let Some(spec) = open_question.ci_rerun_on_yes.clone()
        {
            if actor != boss_protocol::LAST_STATUS_ACTOR_HUMAN {
                return Err(OperatorQuestionAnswerError::Protocol(
                    OperatorQuestionError::ValidationFailed {
                        message: "Only the repo owner can approve a CI check re-run.".to_owned(),
                    },
                ));
            }
            if open_task.status == boss_protocol::TaskStatus::Blocked
                && open_task.blocked_reason.as_deref() == Some("awaiting_operator_answer")
            {
                match super::ci_jobs::execute_owner_approved_ci_rerun(
                    &server_state,
                    &work_db,
                    &open_question,
                    &spec,
                    Some(&provenance),
                )
                .await
                {
                    Ok(super::ci_jobs::OwnerCiRerunOutcome::Executed { touched_work_item_ids }) => {
                        ci_rerun_touched_work_item_ids = touched_work_item_ids;
                    }
                    Ok(super::ci_jobs::OwnerCiRerunOutcome::AlreadyAnswered) => {}
                    Err(super::ci_jobs::OwnerCiRerunError::Validation(message)) => {
                        return Err(OperatorQuestionAnswerError::Protocol(
                            OperatorQuestionError::ValidationFailed { message },
                        ));
                    }
                    Err(super::ci_jobs::OwnerCiRerunError::Provider(err)) => {
                        return Err(OperatorQuestionAnswerError::CiRerunProvider(err));
                    }
                }
            }
        }
    }
    let write_started = Instant::now();
    let result = work_db.answer_operator_question_with_flags(
        &target_id,
        answer,
        server_state.pr_state_checker.as_ref(),
        actor,
        Some(&provenance),
        boss_work_db::AnswerFlags {
            suppress_start,
            candidate_decisions: server_state.feature_flags.is_enabled("candidate_decisions"),
            classified_routing: server_state
                .feature_flags
                .is_enabled("deferred_scope_classified_routing"),
            post_merge_pr_metadata_followup_completion: server_state
                .feature_flags
                .is_enabled(boss_feature_flags::POST_MERGE_PR_METADATA_FOLLOWUP_COMPLETION_FLAG),
        },
    );
    let write_ms = elapsed_ms(write_started);
    match result {
        Ok(outcome) => {
            tracing::info!(%request_id, verb = "answer", elapsed_ms = write_ms, handler_elapsed_ms = elapsed_ms(recv_instant), "operator answer durable write completed");
            if let Some(escalation) = outcome
                .dismissed_plan_escalation
                .as_ref()
                .or(open_plan_escalation.as_ref())
                && let Some(decision) = escalation_decision
            {
                super::gatekeeper::deliver_project_plan_escalation_answer_feedback(
                    &server_state,
                    &work_db,
                    escalation,
                    decision,
                );
            }
            let unchanged = outcome.unchanged;
            if let Some(note) = &outcome.agent_note {
                for execution in work_db.list_executions(Some(&note.work_item_id)).unwrap_or_default() {
                    for run_id in work_db.active_run_ids_for_execution(&execution.id).unwrap_or_default() {
                        server_state.queue_probe(run_id, note.text.clone(), false);
                    }
                }
            }
            let item = outcome.item;
            // An answer that archived the item (an owner `archive` disposition)
            // frees both the latest execution's pane and any worker execution's
            // pane/workspace lease (for example when a progression run raised
            // the card after a failed worker run). Idempotent when already
            // released, and a no-op for any item the answer left open.
            let release_ids = super::handler_helpers::terminal_chore_executions_to_release(&work_db, &item);
            if !release_ids.is_empty() {
                let handler = server_state.completion_handler.clone();
                boss_task_scope::spawn(async move {
                    for execution_id in release_ids {
                        handler.force_release(&execution_id).await;
                    }
                });
            }
            // A bound `stop-worker` cancelled the execution in the answer's
            // transaction; the pane and workspace lease are released here, keyed
            // by run id (the slot registry's key) and then by execution id.
            if !outcome.stopped_execution_ids.is_empty() {
                let handler = server_state.completion_handler.clone();
                let stopped: Vec<(String, Vec<String>)> = outcome
                    .stopped_execution_ids
                    .iter()
                    .map(|execution_id| {
                        let runs = work_db.active_run_ids_for_execution(execution_id).unwrap_or_default();
                        (execution_id.clone(), runs)
                    })
                    .collect();
                boss_task_scope::spawn(async move {
                    for (execution_id, run_ids) in stopped {
                        for run_id in run_ids {
                            handler.force_release(&run_id).await;
                        }
                        handler.force_release(&execution_id).await;
                    }
                });
            }
            let product_id = item.product_id().to_string();
            // A Yes on a prerequisite proposal also created (or linked) a
            // task; the board must refresh that card too.
            let mut changed = vec![work_item_id(&item)];
            changed.extend(outcome.prerequisite_work_item_id);
            changed.extend(outcome.touched_work_item_ids);
            changed.extend(ci_rerun_touched_work_item_ids);
            changed.sort();
            changed.dedup();
            if let Some(dispatch_id) = outcome.dispatch_work_item_id {
                let launch_started = Instant::now();
                let coordinator = server_state.execution_coordinator.clone();
                let launch_request_id = request_id.clone();
                // The answer is committed and the execution it created or
                // resumed is marked operator-forced. Launching is best-effort:
                // when it cannot launch now (a writer is live on the PR, the
                // pool is at its hard cap, preflight, a predecessor lease)
                // the flag stays until the work is admitted or cancelled, and
                // the drain dispatches it as operator-forced once it is ready.
                //
                let mut launch = Box::pin(async move {
                    match coordinator.launch_answered_work(&dispatch_id).await {
                        Ok(worker) => tracing::info!(
                            request_id = %launch_request_id,
                            work_item_id = %dispatch_id,
                            launched = worker.is_some(),
                            elapsed_ms = elapsed_ms(launch_started),
                            "operator answer: launched the work it created",
                        ),
                        Err(err) => tracing::warn!(
                            request_id = %launch_request_id,
                            work_item_id = %dispatch_id,
                            error = %format!("{err:#}"),
                            elapsed_ms = elapsed_ms(launch_started),
                            "operator answer: could not launch the work it created; operator-forced admission is kept",
                        ),
                    }
                });
                // First poll takes the dispatch reservation on this task so
                // the invalidation kick cannot defer the row as pool-exhausted
                // first. Cube lease and pane spawn stay off the handler.
                let finished = std::future::poll_fn(|cx| match launch.as_mut().poll(cx) {
                    std::task::Poll::Ready(()) => std::task::Poll::Ready(true),
                    std::task::Poll::Pending => std::task::Poll::Ready(false),
                })
                .await;
                if !finished {
                    boss_work_db::db_diagnostics::spawn(launch);
                }
            }
            let publication_started = Instant::now();
            let revision = publish_work_invalidation(
                &server_state,
                &session_id,
                &request_id,
                vec![work_product_topic(&product_id)],
                "operator_question_answered",
                Some(product_id),
                changed,
            )
            .await;
            tracing::info!(%request_id, verb = "answer", elapsed_ms = elapsed_ms(publication_started), "operator answer board publication completed");
            Ok(OperatorQuestionAnswerResult {
                item,
                unchanged,
                recorded_answer,
                revision,
            })
        }
        Err(err) => {
            tracing::info!(%request_id, verb = "answer", elapsed_ms = write_ms, error = %format!("{err:#}"), "operator answer refused");
            match err.downcast_ref::<OperatorQuestionError>() {
                Some(error) => Err(OperatorQuestionAnswerError::Protocol(error.clone())),
                None => Err(OperatorQuestionAnswerError::Work(err)),
            }
        }
    }
}
