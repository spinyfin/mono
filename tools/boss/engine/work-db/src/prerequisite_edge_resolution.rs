//! Close a worker's open `link_prerequisite_task` question when the exact
//! `blocks` edge it asked for is added by some other path.
//!
//! A worker that finds its prerequisite missing asks "Wait for X?" and ends its
//! run. If the owner (or the engine's own follow-up gating) adds the same edge
//! first, the question is moot: the dependent already waits for X. Leaving it
//! open would need a separate answer per dependent, so the edge resolves it as
//! a Yes, attributed to the edge rather than to a human.

use super::*;
use boss_protocol::{OperatorAnswer, OperatorAnswerType, OperatorQuestionView};

/// `answered_by` recorded on a question closed by a matching dependency edge.
pub const ANSWERED_BY_DEPENDENCY_EDGE: &str = "dependency_edge";

/// An exact existing edge already supplies the decision requested by the worker.
/// Record that fact before the generic parkability guard rejects dependency waits.
pub(crate) fn answer_existing_link(
    conn: &Connection,
    execution_id: &str,
    proposal_id: &str,
    question: &boss_protocol::OperatorQuestion,
) -> Result<bool> {
    let OperatorAnswerType::LinkPrerequisiteTask {
        work_item_id: prerequisite,
        ..
    } = &question.answer_type
    else {
        return Ok(false);
    };
    let execution = query_execution(conn, execution_id).require("execution", execution_id)?;
    let Some(task) = query_task(conn, &execution.work_item_id)? else {
        return Ok(false);
    };
    if task.deleted_at.is_some()
        || !(matches!(task.status, TaskStatus::Active | TaskStatus::Todo)
            || (task.status == TaskStatus::Blocked && task.blocked_reason.as_deref() == Some("dependency")))
    {
        return Ok(false);
    }
    let linked: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM work_item_dependencies WHERE dependent_id = ?1 AND prerequisite_id = ?2 AND relation = 'blocks')",
        params![task.id, prerequisite], |row| row.get(0),
    )?;
    if !linked {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO operator_questions (id, work_item_id, execution_id, proposal_id, question_json, status, answer_json, answered_by, answered_at, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'answered', ?6, 'dependency_edge', ?7, ?7)",
        params![next_id("oq"), task.id, execution_id, proposal_id, serde_json::to_string(question)?,
            serde_json::to_string(&OperatorAnswer::YesNo { value: true })?, now_string()],
    )?;
    Ok(true)
}

/// Read-only check for an open or `pending_gatekeeper` link-prerequisite
/// question on `dependent_id` naming `prerequisite_id`. Returns `(question_id,
/// execution_id)` when one matches without mutating the database.
pub(crate) fn peek_matching_link_question(
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
) -> Result<Option<(String, String)>> {
    if !dependent_id.starts_with("task_") {
        return Ok(None);
    }
    let linked_question: Option<(String, String, String)> = conn
        .query_row(
            "SELECT 'oq_prom_' || l.id, l.execution_id, COALESCE(l.question_json, q.question_json)
             FROM operator_question_links l JOIN operator_questions q ON q.id = l.canonical_question_id
             WHERE l.work_item_id = ?1 AND l.status = 'open' AND q.status = 'open'",
            [dependent_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((id, execution_id, json)) = linked_question {
        let question: boss_protocol::OperatorQuestion = serde_json::from_str(&json)?;
        return Ok(matches!(
            &question.answer_type,
            OperatorAnswerType::LinkPrerequisiteTask { work_item_id, .. } if work_item_id == prerequisite_id
        )
        .then_some((id, execution_id)));
    }
    let record = conn
        .query_row(
            &format!(
                "{} WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')
                 ORDER BY (status = 'open') DESC, created_at, id LIMIT 1",
                crate::mappers::OPERATOR_QUESTION_RECORD_SELECT
            ),
            [dependent_id],
            crate::mappers::map_question,
        )
        .optional()?;
    let Some(record) = record else {
        return Ok(None);
    };
    Ok(matches!(
        &record.question.answer_type,
        OperatorAnswerType::LinkPrerequisiteTask { work_item_id, .. } if work_item_id == prerequisite_id
    )
    .then_some((record.question.id, record.question.execution_id)))
}

/// Close a matching open or `pending_gatekeeper` link-prerequisite question
/// on `dependent_id` naming `prerequisite_id` (and resolve its gatekeeper
/// event) without mutating `tasks`. Callers that need to preserve queued
/// decisions or restore a progression prior hold run this first, then decide
/// how to update `tasks`.
pub(crate) fn close_matching_link_question(
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
    now_epoch: &str,
) -> Result<Option<OperatorQuestionView>> {
    if !dependent_id.starts_with("task_") {
        return Ok(None);
    }
    let linked_question: Option<String> = conn
        .query_row(
            "SELECT COALESCE(l.question_json, q.question_json)
         FROM operator_question_links l JOIN operator_questions q ON q.id = l.canonical_question_id
         WHERE l.work_item_id = ?1 AND l.status = 'open' AND q.status = 'open'",
            [dependent_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(json) = linked_question {
        let question: boss_protocol::OperatorQuestion = serde_json::from_str(&json)?;
        if !matches!(&question.answer_type, OperatorAnswerType::LinkPrerequisiteTask { work_item_id, .. } if work_item_id == prerequisite_id)
        {
            return Ok(None);
        }
        materialize_linked_question(conn, dependent_id, now_epoch)?;
    }
    let record = conn
        .query_row(
            &format!(
                "{} WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')
                 ORDER BY (status = 'open') DESC, created_at, id LIMIT 1",
                crate::mappers::OPERATOR_QUESTION_RECORD_SELECT
            ),
            [dependent_id],
            crate::mappers::map_question,
        )
        .optional()?;
    let Some(record) = record else {
        return Ok(None);
    };
    let OperatorAnswerType::LinkPrerequisiteTask { work_item_id, .. } = &record.question.answer_type else {
        return Ok(None);
    };
    if work_item_id != prerequisite_id {
        return Ok(None);
    }
    // Preserve each waiter's own prerequisite and asking execution. Promoting
    // before closing the canonical row leaves no open link to an answered card.
    let linked_ids = {
        let mut stmt = conn.prepare(
            "SELECT work_item_id FROM operator_question_links WHERE canonical_question_id = ?1 AND status = 'open'",
        )?;
        stmt.query_map([&record.question.id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in linked_ids {
        materialize_linked_question(conn, &id, now_epoch)?;
    }
    let answer = OperatorAnswer::YesNo { value: true };
    let changed = conn.execute(
        "UPDATE operator_questions SET status = 'answered', answer_json = ?2,
         answered_by = ?4, answered_at = ?3 WHERE id = ?1 AND status IN ('open', 'pending_gatekeeper')",
        params![
            record.question.id,
            serde_json::to_string(&answer)?,
            now_epoch,
            ANSWERED_BY_DEPENDENCY_EDGE
        ],
    )?;
    if changed != 1 {
        return Ok(None);
    }
    conn.execute(
        "UPDATE gatekeeper_events SET state = 'resolved', disposition = 'answered',
         decision_summary = 'The task already waits on that prerequisite.', resolved_at = ?2
         WHERE operator_question_id = ?1 AND state IN ('queued', 'evaluating')",
        params![record.question.id, now_epoch],
    )?;
    tracing::info!(
        work_item_id = dependent_id,
        prerequisite_id,
        question_id = %record.question.id,
        "link question answered by the matching dependency edge",
    );
    Ok(Some(record.question))
}

/// Leave `blocked` / `awaiting_*` and restore `autostart = 1` (cleared when a
/// worker's link question parked the task) so the engine auto-block that
/// follows re-parks the task as `blocked` / `dependency` when gated, or leaves
/// it dispatchable in `todo` when the prerequisite is already done.
pub(crate) fn release_task_for_resolved_link_question(
    conn: &Connection,
    dependent_id: &str,
    now_epoch: &str,
    actor: &str,
) -> Result<()> {
    crate::task_status_audit::execute(
        conn,
        "resolve_matching_link_question",
        actor,
        "UPDATE tasks SET status = CASE WHEN status = 'blocked' THEN 'todo' ELSE status END, blocked_reason = NULL, blocked_detail = NULL,
         autostart = 1, last_status_actor = ?2, updated_at = ?3
         WHERE id = ?1 AND (status = 'active' OR (status = 'blocked' AND blocked_reason IN ('awaiting_operator_answer', 'awaiting_gatekeeper')))",
        params![dependent_id, actor, now_epoch],
    )?;
    Ok(())
}

/// If `dependent_id` has an open link question naming exactly `prerequisite_id`,
/// answer it Yes and restore `todo`/`autostart` so the subsequent engine
/// auto-block can park the dependent as `blocked`/`dependency` (or leave it
/// dispatchable in `todo` when the prerequisite is already done). Returns the
/// resolved question; the caller must run the engine auto-block first (which
/// skips an already-blocked dependent and reaps any live asking run) and then
/// queue the continuation execution and stamp the answered-waiting marker via
/// [`queue_after_edge`] and `prerequisite_question::stamp_answered_waiting`.
/// Other prerequisites and other question kinds are left open.
pub(crate) fn resolve_matching_link_question(
    conn: &Connection,
    dependent_id: &str,
    prerequisite_id: &str,
    now_epoch: &str,
    actor: &str,
) -> Result<Option<OperatorQuestionView>> {
    let Some(question) = close_matching_link_question(conn, dependent_id, prerequisite_id, now_epoch)? else {
        return Ok(None);
    };
    release_task_for_resolved_link_question(conn, dependent_id, now_epoch, actor)?;
    let mut pending = PendingEvents::new();
    crate::deferred_scope_owner_gate::raise_pending_major_deferrals_after_question_close(
        conn,
        &mut pending,
        dependent_id,
    )?;
    Ok(Some(question))
}

/// Materialize the linked item's own question before applying an independent
/// edge answer, or before its canonical card closes. Keep unanswered waiters
/// answerable with their original question and execution metadata.
pub(crate) fn materialize_linked_question(conn: &Connection, item_id: &str, now: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, stuck_classification)
         SELECT 'oq_prom_' || l.id, l.work_item_id, l.execution_id, l.proposal_id,
                COALESCE(l.question_json, q.question_json), 'open', l.created_at, q.stuck_classification
         FROM operator_question_links l JOIN operator_questions q ON q.id = l.canonical_question_id
         WHERE l.work_item_id = ?1 AND l.status = 'open' AND q.status = 'open'",
        [item_id],
    )?;
    conn.execute(
        "UPDATE operator_question_links SET status = 'withdrawn', withdrawn_reason = 'promoted_to_canonical', resolved_at = ?2
         WHERE work_item_id = ?1 AND status = 'open'
           AND EXISTS (SELECT 1 FROM operator_questions q WHERE q.id = 'oq_prom_' || operator_question_links.id)",
        params![item_id, now],
    )?;
    conn.execute(
        "UPDATE tasks SET blocked_detail = (
             SELECT json_extract(q.question_json, '$.text') FROM operator_questions q
             WHERE q.work_item_id = ?1 AND q.status = 'open'
         ) WHERE id = ?1 AND status = 'blocked' AND blocked_reason = 'awaiting_operator_answer'",
        [item_id],
    )?;
    Ok(())
}

pub(crate) fn queue_after_edge(conn: &Connection, dependent_id: &str, question: &OperatorQuestionView) -> Result<()> {
    if let Some(task) = query_task(conn, dependent_id)? {
        if deps::gating_prereqs_for(conn, dependent_id)?.is_empty() {
            crate::prerequisite_question::queue_ready_execution(conn, &task, question)?;
        } else {
            crate::prerequisite_question::queue_gated_execution(conn, &task, question)?;
        }
    }
    Ok(())
}
