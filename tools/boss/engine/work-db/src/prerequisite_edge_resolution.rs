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
    if !dependent_id.starts_with("task_") {
        return Ok(None);
    }
    let linked_question: Option<String> = conn
        .query_row(
            "SELECT COALESCE(l.question_json, q.question_json)
         FROM operator_question_links l JOIN operator_questions q ON q.id = l.canonical_question_id
         WHERE l.work_item_id = ?1 AND l.status = 'open' AND q.status IN ('open', 'pending_gatekeeper')",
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
        promote_item_link(conn, dependent_id, now_epoch)?;
    }
    let record = conn
        .query_row(
            &format!(
                "{} WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')
                 ORDER BY CASE status WHEN 'open' THEN 0 ELSE 1 END, created_at ASC, id ASC LIMIT 1",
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
        promote_item_link(conn, &id, now_epoch)?;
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
    if !matches!(actor, "human" | "boss") {
        conn.execute(
            "UPDATE gatekeeper_events
             SET state = 'resolved',
                 disposition = 'question_withdrawn',
                 decision_summary = 'question withdrawn: dependency_edge',
                 resolved_at = ?3
             WHERE state IN ('queued', 'evaluating')
               AND (operator_question_id = ?1 OR (?2 IS NOT NULL AND id = ?2))",
            params![record.question.id, record.gatekeeper_event_id, now_epoch],
        )?;
    }
    // Leave `blocked` / `awaiting_operator_answer` (or `awaiting_gatekeeper`)
    // and restore `autostart = 1` (cleared when the question parked the task)
    // so the engine auto-block that follows re-parks the task as `blocked` /
    // `dependency` when gated, or leaves it dispatchable in `todo` when the
    // prerequisite is already done.
    crate::task_status_audit::execute(
        conn,
        "resolve_matching_link_question",
        actor,
        "UPDATE tasks SET status = CASE WHEN status = 'blocked' THEN 'todo' ELSE status END, blocked_reason = NULL, blocked_detail = NULL,
         autostart = 1, last_status_actor = ?2, updated_at = ?3
         WHERE id = ?1 AND (status = 'active' OR (status = 'blocked' AND blocked_reason IN ('awaiting_operator_answer', 'awaiting_gatekeeper')))",
        params![dependent_id, actor, now_epoch],
    )?;
    tracing::info!(
        work_item_id = dependent_id,
        prerequisite_id,
        question_id = %record.question.id,
        "link question answered by the matching dependency edge",
    );
    Ok(Some(record.question))
}

/// Materialize the linked item's own question before applying an independent
/// edge answer, or before its canonical card closes. Keep unanswered waiters
/// answerable with their original question and execution metadata.
fn promote_item_link(conn: &Connection, item_id: &str, now: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO operator_questions
         (id, work_item_id, execution_id, proposal_id, question_json, status, created_at, stuck_classification)
         SELECT 'oq_prom_' || l.id, l.work_item_id, l.execution_id, l.proposal_id,
                COALESCE(l.question_json, q.question_json), 'open', l.created_at, q.stuck_classification
         FROM operator_question_links l JOIN operator_questions q ON q.id = l.canonical_question_id
         WHERE l.work_item_id = ?1 AND l.status = 'open' AND q.status IN ('open', 'pending_gatekeeper')",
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

/// Complete an asking execution whose prerequisite link question was already
/// answered by an existing or concurrently added `blocks` dependency edge.
/// Parks the asking execution in `waiting_dependency` (rather than failing it)
/// whenever the task remains gated on its prerequisite.
pub(crate) fn try_finish_edge_answered_completion(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    execution: &boss_protocol::WorkExecution,
    trimmed_summary: &str,
    now: &str,
    released_lease_id: Option<String>,
    released_workspace_id: Option<String>,
) -> Result<Option<crate::WorkerFailureCompletion>> {
    let execution_id = execution.id.as_str();
    let work_item_id = execution.work_item_id.as_str();
    let Some(record) = tx
        .query_row(
            &format!(
                "{} WHERE execution_id = ?1 AND status = 'answered' AND answered_by = 'dependency_edge' ORDER BY answered_at DESC LIMIT 1",
                crate::mappers::OPERATOR_QUESTION_RECORD_SELECT
            ),
            [execution_id],
            crate::mappers::map_question,
        )
        .optional()?
    else {
        return Ok(None);
    };

    exec_tail::preserve_execution_workspace_preference(tx, execution_id)?;
    let has_gating_prereqs = !deps::gating_prereqs_for(tx, work_item_id)?.is_empty();
    if has_gating_prereqs {
        crate::task_status_audit::execute(
            tx,
            "edge_answer_completion",
            "engine",
            "UPDATE tasks
             SET status = 'blocked',
                 blocked_reason = 'dependency',
                 autostart = 1,
                 last_status_actor = 'engine',
                 updated_at = ?2
             WHERE id = ?1
               AND deleted_at IS NULL
               AND (status IN ('active', 'todo')
                    OR (status = 'blocked'
                        AND blocked_reason IN ('dependency', 'awaiting_operator_answer', 'awaiting_gatekeeper')))",
            params![work_item_id, now],
        )?;
        crate::prerequisite_question::stamp_answered_waiting(tx, work_item_id)?;
    } else {
        crate::task_status_audit::execute(
            tx,
            "edge_answer_completion",
            "engine",
            "UPDATE tasks
             SET status = 'todo',
                 blocked_reason = NULL,
                 blocked_detail = NULL,
                 autostart = 1,
                 last_status_actor = 'engine',
                 updated_at = ?2
             WHERE id = ?1
               AND deleted_at IS NULL
               AND (status = 'active'
                    OR (status = 'blocked'
                        AND blocked_reason IN ('dependency', 'awaiting_operator_answer', 'awaiting_gatekeeper')))",
            params![work_item_id, now],
        )?;
    }
    stage_task_board_change(pending, tx, work_item_id)?;

    let run_summary = if trimmed_summary.is_empty() {
        "Waiting on linked prerequisite"
    } else {
        trimmed_summary
    };
    tx.execute(
        "UPDATE work_runs
         SET status = 'completed',
             error_text = NULL,
             result_summary = ?2,
             persona_lease_active = 0,
             finished_at = COALESCE(finished_at, ?3)
         WHERE execution_id = ?1
           AND id = (
               SELECT id FROM work_runs
               WHERE execution_id = ?1
               ORDER BY created_at DESC, id DESC
               LIMIT 1
           )",
        params![execution_id, run_summary, now],
    )?;

    let other_non_terminal: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM work_executions
             WHERE work_item_id = ?1
               AND id != ?2
               AND status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
         )",
        params![work_item_id, execution_id],
        |row| row.get(0),
    )?;
    let can_park_in_place = has_gating_prereqs
        && !other_non_terminal
        && parking::upkeep_eligible(tx, work_item_id)?
        && execution.kind != boss_protocol::ExecutionKind::RevisionImplementation
        && !super::dispatch_admission::primary_pr_awaits_review(tx, work_item_id)?;

    if can_park_in_place {
        tx.execute(
            "UPDATE work_executions
             SET status = 'waiting_dependency',
                 allow_dirty = CASE WHEN preferred_workspace_id IS NOT NULL THEN 1 ELSE allow_dirty END,
                 prefer_is_soft = CASE WHEN preferred_workspace_id IS NOT NULL THEN 1 ELSE prefer_is_soft END,
                 started_at = NULL,
                 finished_at = NULL,
                 last_error = NULL,
                 cancel_reason = NULL,
                 stop_seen = 0,
                 run_done_declared_at = NULL,
                 run_done_outcome = NULL,
                 run_undeclared_at = NULL,
                 dispatch_wait_reason = NULL,
                 dispatch_wait_since = NULL,
                 dispatch_wait_blocker_id = NULL
             WHERE id = ?1",
            [execution_id],
        )?;
        clear_spurious_sol_failure(tx, work_item_id, execution_id)?;
        let updated_execution = query_execution(tx, execution_id).require("execution", execution_id)?;
        stage_execution_status_changed(pending, &updated_execution);
        let task = query_task(tx, work_item_id)?;
        return Ok(Some(crate::WorkerFailureCompletion {
            attentions: Vec::new(),
            execution: updated_execution,
            work_item: task.map(task_to_item),
            released_lease_id,
            released_workspace_id,
        }));
    }

    tx.execute(
        "UPDATE work_executions
         SET status = 'cancelled',
             cancel_reason = 'dependency blocked',
             run_done_declared_at = NULL,
             run_done_outcome = NULL,
             finished_at = ?2
         WHERE id = ?1",
        params![execution_id, now],
    )?;
    clear_spurious_sol_failure(tx, work_item_id, execution_id)?;
    if execution.kind == boss_protocol::ExecutionKind::RevisionImplementation {
        if let Some(task_row) = query_task(tx, work_item_id)?
            && parking::upkeep_eligible(tx, work_item_id)?
        {
            reconcile_revision_execution(pending, tx, &mut ExecutionReconcileResult::default(), &task_row)?;
        }
    } else {
        queue_after_edge(tx, work_item_id, &record.question)?;
    }
    let task = query_task(tx, work_item_id)?;
    let updated_execution = query_execution(tx, execution_id).require("execution", execution_id)?;
    stage_execution_terminal(pending, tx, execution_id, work_item_id)?;
    Ok(Some(crate::WorkerFailureCompletion {
        attentions: Vec::new(),
        execution: updated_execution,
        work_item: task.map(task_to_item),
        released_lease_id,
        released_workspace_id,
    }))
}

fn clear_spurious_sol_failure(conn: &Connection, work_item_id: &str, execution_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM sol_failed_work_items
         WHERE work_item_id = ?1
           AND NOT EXISTS (
               SELECT 1 FROM work_executions
               WHERE work_item_id = ?1
                 AND id != ?2
                 AND (status IN ('failed', 'orphaned')
                      OR run_undeclared_at IS NOT NULL
                      OR run_done_outcome = 'blocked')
           )",
        params![work_item_id, execution_id],
    )?;
    Ok(())
}

/// Preserve any `pending_gatekeeper` question as a Notifications attention
/// before withdrawing questions on an item that became unparkable.
pub(crate) fn withdraw_unparkable_questions_preserving_pending(
    tx: &rusqlite::Transaction<'_>,
    work_item_id: &str,
    execution_id: &str,
    pending_gatekeeper: bool,
    question: Option<&boss_protocol::OperatorQuestion>,
    attentions: &mut Vec<(boss_protocol::Attention, boss_protocol::AttentionGroup)>,
) -> Result<()> {
    if pending_gatekeeper
        && let Some(task) = query_task(tx, work_item_id)?.filter(|t| t.deleted_at.is_none() && !t.status.is_terminal())
        && let Some(q) = question
    {
        let pending_id: Option<String> = tx
            .query_row(
                "SELECT id FROM operator_questions
                 WHERE execution_id = ?1 AND status = 'pending_gatekeeper'
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                [execution_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(oq_id) = pending_id {
            attentions.push(super::attentions::worker_questions::create_for_question_in_tx(
                tx,
                &task,
                execution_id,
                &oq_id,
                q,
            )?);
        }
    }
    super::pr_flow::withdraw_questions(tx, work_item_id, "task_not_parkable")
}
