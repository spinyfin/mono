//! Close a worker's open `link_prerequisite_task` question when the exact
//! `blocks` edge it asked for is added by some other path.
//!
//! A worker that finds its prerequisite missing asks "Wait for X?" and ends its
//! run. If the owner (or the engine's own follow-up gating) adds the same edge
//! first, the question is moot: the dependent already waits for X. Leaving it
//! open would need a separate answer per dependent, so the edge resolves it as
//! a Yes, attributed to the edge rather than to a human.

use super::*;
use boss_protocol::{OperatorAnswer, OperatorAnswerType};

/// `answered_by` recorded on a question closed by a matching dependency edge.
pub const ANSWERED_BY_DEPENDENCY_EDGE: &str = "dependency_edge";

/// If `dependent_id` has an open link question naming exactly `prerequisite_id`,
/// answer it Yes and park the dependent the way an owner's Yes would (a gated
/// continuation execution and the answered-waiting marker). Returns whether a
/// question was resolved. Other prerequisites and other question kinds are left
/// open. Must run before the engine auto-block, which leaves an already
/// `blocked` dependent untouched.
pub(crate) fn resolve_matching_link_question(
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
    now_epoch: &str,
    actor: &str,
) -> Result<bool> {
    if !dependent_id.starts_with("task_") {
        return Ok(false);
    }
    let record = conn
        .query_row(
            &format!(
                "{} WHERE work_item_id = ?1 AND status = 'open'",
                crate::mappers::OPERATOR_QUESTION_RECORD_SELECT
            ),
            [dependent_id],
            crate::mappers::map_question,
        )
        .optional()?;
    let Some(record) = record else {
        return Ok(false);
    };
    let OperatorAnswerType::LinkPrerequisiteTask { work_item_id, .. } = &record.question.answer_type else {
        return Ok(false);
    };
    if work_item_id != prerequisite_id {
        return Ok(false);
    }
    let answer = OperatorAnswer::YesNo { value: true };
    let changed = conn.execute(
        "UPDATE operator_questions SET status = 'answered', answer_json = ?2,
         answered_by = ?4, answered_at = ?3 WHERE id = ?1 AND status = 'open'",
        params![
            record.question.id,
            serde_json::to_string(&answer)?,
            now_epoch,
            ANSWERED_BY_DEPENDENCY_EDGE
        ],
    )?;
    if changed != 1 {
        return Ok(false);
    }
    // Leave `blocked` / `awaiting_operator_answer` and restore `autostart = 1`
    // (cleared when the question parked the task) so the engine auto-block that
    // follows re-parks the task as `blocked` / `dependency` when gated, or
    // leaves it dispatchable in `todo` when the prerequisite is already done.
    crate::task_status_audit::execute(
        conn,
        "resolve_matching_link_question",
        actor,
        "UPDATE tasks SET status = 'todo', blocked_reason = NULL, blocked_detail = NULL,
         autostart = 1, last_status_actor = ?2, updated_at = ?3
         WHERE id = ?1 AND status = 'blocked' AND blocked_reason = 'awaiting_operator_answer'",
        params![dependent_id, actor, now_epoch],
    )?;
    if let Some(task) = query_task(conn, dependent_id)? {
        if deps::gating_prereqs_for(conn, &task.id)?.is_empty() {
            crate::prerequisite_question::queue_ready_execution(conn, &task, &record.question)?;
        } else {
            crate::prerequisite_question::queue_gated_execution(conn, &task, &record.question)?;
        }
    }
    tracing::info!(
        work_item_id = dependent_id,
        prerequisite_id,
        question_id = %record.question.id,
        "link question answered by the matching dependency edge",
    );
    Ok(true)
}
