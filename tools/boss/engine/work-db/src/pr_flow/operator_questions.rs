//! Operator-question storage: the `operator_questions` table migrations,
//! question insertion/withdrawal, and related re-exports. Read and answer
//! APIs live in `crate::question_lookup`.

use super::*;
use crate::prerequisite_question::RestartOptions;
use boss_protocol::{OperatorQuestion, OperatorQuestionError, OperatorQuestionStatus, OperatorQuestionView};

#[path = "../question_dismissal.rs"]
pub(crate) mod question_dismissal;
#[path = "../question_restart.rs"]
pub(crate) mod question_restart;

/// Runtime feature flags and options that shape how an operator answer is
/// applied, grouped so the answer entry point stays under clippy's
/// `too_many_arguments` threshold.
#[derive(Debug, Clone, Copy)]
pub struct AnswerFlags {
    pub suppress_start: bool,
    pub post_merge_pr_metadata_followup_completion: bool,
}

// Durable questions attached to blocked completion declarations.

/// Priority order for open operator questions on one work item: worker cards
/// first, then candidate Raise cards, then origin-gap decisions. Used by
/// task-id lookups (`select_open_question_by_item_order_sql`); the
/// `open_operator_questions` view in the schema baseline encodes the same order.
pub(crate) const OPEN_QUESTION_KIND_PRIORITY: &[&str] = &["worker", "candidate_review", "origin_gap"];

/// Newest open question ordered by [`OPEN_QUESTION_KIND_PRIORITY`] (worker,
/// then candidate Raise, then origin gap), then history.
pub(crate) fn select_open_question_by_item_order_sql() -> String {
    let whens: String = OPEN_QUESTION_KIND_PRIORITY
        .iter()
        .enumerate()
        .map(|(rank, kind)| format!("WHEN '{kind}' THEN {rank} "))
        .collect();
    let fallback = OPEN_QUESTION_KIND_PRIORITY.len();
    format!(
        "(status = 'open') DESC, CASE COALESCE(question_kind, 'worker') {whens}ELSE {fallback} END ASC, created_at DESC, id DESC"
    )
}

pub(crate) fn withdraw_questions(conn: &Connection, work_item_id: &str, reason: &str) -> Result<()> {
    conn.execute(
        &format!(
            "UPDATE operator_questions SET status = 'withdrawn', withdrawn_reason = ?2
             WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')
               AND {worker}",
            worker = crate::review_retry::WORKER_QUESTION_PREDICATE_SQL
        ),
        params![work_item_id, reason],
    )?;
    crate::question_dedup::withdraw_links(conn, work_item_id, reason)?;
    Ok(())
}

#[doc(hidden)]
pub use test_support::insert_question;

/// Whether this work item can park on a question or an auto-applied split.
///
/// Active and Todo can. A task already blocked awaiting an operator answer
/// or the gatekeeper can too: the engine may re-raise a replacement
/// question while the task is still waiting on the human or on an in-flight
/// evaluation. A progression run is sent to an item that is already stuck,
/// so any non-terminal open item can park on its question; `progression_done`
/// moves the item when the run ends. Terminal rows, deleted rows, and domain
/// holds (`ci_failure`, `merge_conflict`, …) stay as they are.
pub(crate) fn question_parkable(task: &Task, execution_kind: ExecutionKind) -> bool {
    if task.deleted_at.is_some() {
        return false;
    }
    let progression_ask = execution_kind == ExecutionKind::Progression && !task.status.is_terminal();
    progression_ask
        || matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
        || (task.status == TaskStatus::Blocked
            && matches!(
                task.blocked_reason.as_deref(),
                Some("awaiting_operator_answer" | boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER)
            ))
}

/// Outcome of [`insert_question_with_liveness`].
pub(crate) enum QuestionInsertOutcome {
    /// A new open `operator_questions` row was inserted with this id.
    Opened(String),
    /// The item was linked to an existing open canonical question with this id.
    Linked(String),
    /// The item could not park on the question.
    NotParkable,
}

/// Persist the pre-transaction observation, rechecking durable eligibility, and
/// append any fallback attentions created while clearing a lingering
/// `pending_gatekeeper` row to `preserved_attentions` for post-commit
/// `AttentionCreated` publication.
///
/// Returns [`QuestionInsertOutcome::Opened`] with the inserted question id when
/// a new open row was created, [`QuestionInsertOutcome::Linked`] with the
/// canonical question id when `dedup_payload` is supplied and a matching open
/// question already exists on the same PR or parent chain, or
/// [`QuestionInsertOutcome::NotParkable`] when the task could not park on it.
pub(crate) fn insert_question_with_liveness(
    conn: &Connection,
    execution_id: &str,
    proposal_id: &str,
    question: &OperatorQuestion,
    worker: Option<&crate::stuck_report::QuestionWorkerObservation>,
    dedup_payload: Option<&serde_json::Value>,
    preserved_attentions: &mut Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
) -> Result<QuestionInsertOutcome> {
    question
        .answer_type
        .validate_for_creation()
        .map_err(anyhow::Error::msg)?;
    let execution = query_execution(conn, execution_id).require("execution", execution_id)?;
    // Every work-item kind that can run a worker gets a question row: a
    // chore or followup that stops on a human decision is waiting on that
    // decision exactly like a task is, and the kanban card is the only
    // surface where this decision can be answered. The row is `open` only when
    // the item can actually park on it (see `record_worker_failure_or_question`).
    let Some(task) = query_task(conn, &execution.work_item_id)? else {
        return Ok(QuestionInsertOutcome::NotParkable);
    };
    // Open only when the item can actually park on the question. Shared with
    // over-limit auto-split so a helper execution cannot wipe a domain hold.
    let parkable = question_parkable(&task, execution.kind);
    if let Some(payload) = dedup_payload
        && let Some(linked) = crate::question_dedup::try_link_to_canonical_question(
            conn,
            None,
            &task,
            parkable,
            (execution_id, proposal_id),
            question,
            payload,
        )?
    {
        preserved_attentions.extend(linked.preserved_attentions);
        return Ok(QuestionInsertOutcome::Linked(linked.canonical_id));
    }
    let question_id = next_id("oq");
    let preserved = crate::gatekeeper::insert_question_row(
        conn,
        &task,
        (execution_id, proposal_id, &question_id),
        question,
        worker,
        (if parkable { "open" } else { "withdrawn" }, None),
    )?;
    preserved_attentions.extend(preserved);
    Ok(if parkable {
        QuestionInsertOutcome::Opened(question_id)
    } else {
        QuestionInsertOutcome::NotParkable
    })
}

pub(crate) use crate::mappers::{OPERATOR_QUESTION_RECORD_SELECT, map_question};


pub use crate::operator_answer_outcome::OperatorAnswerOutcome;
pub(crate) use crate::proposals::{
    authorization_block, choice_block, declined_block, file_count_bypass_authorization_block,
};

#[doc(hidden)]
mod test_support {
    use super::*;

    /// Insert a question without host observations in storage-only tests.
    #[doc(hidden)]
    pub fn insert_question(
        conn: &Connection,
        execution_id: &str,
        proposal_id: &str,
        question: &OperatorQuestion,
    ) -> Result<()> {
        let mut ignored = Vec::new();
        let _ = insert_question_with_liveness(
            conn,
            execution_id,
            proposal_id,
            question,
            None,
            Some(&crate::question_dedup::proposal_payload(conn, proposal_id)?),
            &mut ignored,
        )?;
        Ok(())
    }
}
