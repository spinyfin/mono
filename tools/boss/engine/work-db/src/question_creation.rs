//! Store operator questions with their eligibility and progression premises.
use super::*;
use boss_protocol::OperatorQuestion;

/// Insert a question without host observations in storage-only tests.
#[cfg(any(test, feature = "test-support"))]
pub fn insert_question(
    conn: &Connection,
    execution_id: &str,
    proposal_id: &str,
    question: &OperatorQuestion,
) -> Result<()> {
    let _ = insert_question_with_liveness(conn, execution_id, proposal_id, question, None)?;
    Ok(())
}

/// Persist the pre-transaction observation, rechecking durable eligibility.
/// Returns the inserted question id when the row was opened (parkable), or
/// `None` when the task could not park on it.
pub(super) fn insert_question_with_liveness(
    conn: &Connection,
    execution_id: &str,
    proposal_id: &str,
    question: &OperatorQuestion,
    worker: Option<&super::stuck_report::QuestionWorkerObservation>,
) -> Result<Option<String>> {
    insert_question_with_liveness_and_payload(conn, execution_id, proposal_id, question, worker, None)
}

/// [`insert_question_with_liveness`] with the raw `run_done` payload when the
/// caller has not yet inserted the `worker_proposals` row.
pub(super) fn insert_question_with_liveness_and_payload(
    conn: &Connection,
    execution_id: &str,
    proposal_id: &str,
    question: &OperatorQuestion,
    worker: Option<&super::stuck_report::QuestionWorkerObservation>,
    payload_json: Option<&str>,
) -> Result<Option<String>> {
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
        return Ok(None);
    };
    // Open only when the item can actually park on the question. Active and
    // Todo can. A task already blocked awaiting this same operator answer
    // can too: the engine may re-raise after a withdrawal while the task is
    // still waiting on the human. Any other blocked reason, an archived or
    // deleted item, or a work item that is not a task, is withdrawn as
    // `task_not_parkable`.
    // A progression run is sent to an item that is already stuck, so it is
    // rarely `active` or `todo` (a `blocked` or `in_review` item is the usual
    // case). Its question is the one human hold for that item, so any open item
    // can park on it; `progression_done` moves the item when the run ends.
    let progression_ask = execution.kind == ExecutionKind::Progression && !task.status.is_terminal();
    let parkable = task.deleted_at.is_none()
        && (progression_ask
            || matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
            || (task.status == TaskStatus::Blocked
                && task.blocked_reason.as_deref() == Some("awaiting_operator_answer")));
    let stuck_classification = if task.blocked_reason.is_some() || task.dispatch_failed_reason.is_some() {
        let durable = super::stuck_report::classification(conn, &task, None)?;
        if let Some(worker) = worker
            && worker.still_eligible(conn, &task, &durable)?
        {
            "S15_orphan_live_pid".to_owned()
        } else {
            durable
        }
    } else if progression_ask {
        super::stuck_report::classification(conn, &task, None)?
    } else {
        "S8_operator_question".to_owned()
    };
    let question_id = next_id("oq");
    let premises = if parkable && progression_ask {
        let stored_payload: Option<String> = if payload_json.is_none() {
            conn.query_row(
                "SELECT payload_json FROM worker_proposals WHERE id = ?1",
                [proposal_id],
                |row| row.get(0),
            )
            .optional()?
        } else {
            None
        };
        let raw_payload = payload_json.or(stored_payload.as_deref());
        Some(crate::answer_actions::capture_for_progression_run(
            conn,
            &execution,
            &task,
            question,
            &stuck_classification,
            raw_payload,
        )?)
    } else {
        None
    };
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            question_id,
            task.id,
            execution_id,
            proposal_id,
            serde_json::to_string(question)?,
            if parkable { "open" } else { "withdrawn" },
            if parkable { None } else { Some("task_not_parkable") },
            now_string(),
            stuck_classification
        ],
    )?;
    if let Some(premises) = &premises {
        crate::answer_actions::store_question_premises(conn, &question_id, premises)?;
    }
    Ok(parkable.then_some(question_id))
}
