//! Operator-question storage: the `operator_questions` table migrations,
//! question insertion/withdrawal, and the `WorkDb` read/answer APIs.

use super::*;
use crate::prerequisite_question::RestartOptions;
use boss_protocol::{
    OperatorAnswer, OperatorQuestion, OperatorQuestionError, OperatorQuestionRecord, OperatorQuestionStatus,
    OperatorQuestionView,
};

#[path = "../question_dismissal.rs"]
pub(crate) mod question_dismissal;
#[path = "../question_restart.rs"]
pub(crate) mod question_restart;

pub(crate) const OPERATOR_QUESTION_STUCK_CLASSIFICATION_MIGRATION_ID: &str =
    "20261029_1807_operator_question_stuck_classification";

/// Records which stuck state a question was filed in, so the stuck report can
/// count questions by kind long after the item has moved on. Rows filed before
/// this column existed read as `unknown_legacy`.
pub(crate) fn migrate_operator_question_stuck_classification(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "operator_questions", "stuck_classification")? {
        conn.execute_batch(
            "ALTER TABLE operator_questions ADD COLUMN stuck_classification TEXT NOT NULL DEFAULT 'unknown_legacy'",
        )?;
    }
    Ok(())
}

// Durable questions attached to blocked completion declarations.
pub(crate) fn migrate_operator_questions(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS operator_questions (
            id TEXT PRIMARY KEY,
            work_item_id TEXT NOT NULL,
            execution_id TEXT NOT NULL,
            proposal_id TEXT NOT NULL,
            question_json TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('open', 'answered', 'withdrawn')),
            answer_json TEXT,
            answered_by TEXT,
            answered_at TEXT,
            withdrawn_reason TEXT,
            created_at TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS operator_questions_one_open_per_item
            ON operator_questions(work_item_id) WHERE status = 'open';
        CREATE INDEX IF NOT EXISTS operator_questions_by_item
            ON operator_questions(work_item_id, created_at);
        DROP VIEW IF EXISTS open_operator_questions;
        CREATE VIEW open_operator_questions AS
            SELECT work_item_id, json_patch(question_json,
                json_object('id', id, 'asked_at', created_at, 'execution_id', execution_id,
                    'run_summary', (SELECT json_extract(payload_json, '$.summary') FROM worker_proposals
                        WHERE worker_proposals.id = operator_questions.proposal_id))) AS view_json
            FROM operator_questions WHERE status = 'open';
        CREATE TRIGGER IF NOT EXISTS operator_questions_task_override
        AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
        WHEN NEW.deleted_at IS NOT OLD.deleted_at
          OR NEW.status IS NOT OLD.status
          OR NEW.blocked_reason IS NOT OLD.blocked_reason
        BEGIN
            UPDATE operator_questions
            SET status = 'withdrawn', withdrawn_reason = CASE
                WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'
                WHEN NEW.status != 'blocked' THEN 'status_edited'
                ELSE 'reason_edited' END
            WHERE work_item_id = NEW.id AND status = 'open'
              AND (NEW.deleted_at IS NOT NULL
                OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                    AND NEW.blocked_reason IS NOT 'awaiting_operator_answer'));
        END;",
    )?;
    Ok(())
}

/// Newest open worker question, then an open candidate Raise, then history.
pub(crate) const SELECT_OPEN_QUESTION_BY_ITEM_ORDER_SQL: &str =
    "(status = 'open') DESC, (COALESCE(question_kind, 'worker') = 'worker') DESC, created_at DESC, id DESC";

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

/// Insert a question without host observations in storage-only tests.
#[cfg(any(test, feature = "test-support"))]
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
