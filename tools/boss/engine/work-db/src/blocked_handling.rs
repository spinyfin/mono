//! Durable side of acting on a worker's "I cannot finish".
//!
//! Gates that exist to stop a false claim of success must not refuse an honest
//! report that the run could not succeed, and a recorded blocker must not leave
//! its work item waiting on something that already happened.

use super::*;
use boss_engine_storage_values::attention_kinds::{WORKER_BLOCKED_ATTENTION_KIND, WORKER_ESCALATION_ATTENTION_KIND};

/// Missing metadata keeps the behaviour on (default-on kill switch).
pub(crate) fn honored(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [boss_feature_flags::HONOR_BLOCKED_DECLARATIONS_FLAG],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// An outcome that reports unfinished work and claims no success.
pub(crate) fn claims_no_success(outcome: boss_protocol::RunDoneOutcome) -> bool {
    use boss_protocol::RunDoneOutcome;
    match outcome {
        RunDoneOutcome::Blocked | RunDoneOutcome::WaitingPrerequisites => true,
        RunDoneOutcome::Delivered | RunDoneOutcome::NoChangesNeeded => false,
    }
}

/// Rows of `tasks` parked on a request to wait for a task that has since
/// finished. Nothing cascades to them, since the edge they asked for does not
/// exist yet, so the dependency sweep has to nominate them itself.
pub(crate) const AWAITING_FINISHED_LINK_SQL: &str = "
    blocked_reason IN ('awaiting_operator_answer', 'awaiting_gatekeeper')
    AND (
        EXISTS (SELECT 1 FROM operator_questions q
                JOIN tasks p ON p.id = json_extract(q.question_json, '$.answer_type.work_item_id')
                WHERE q.work_item_id = tasks.id AND q.status IN ('open', 'pending_gatekeeper')
                  AND json_extract(q.question_json, '$.answer_type.kind') = 'link_prerequisite_task'
                  AND p.status = 'done' AND p.deleted_at IS NULL)
        OR EXISTS (SELECT 1 FROM operator_question_links l
                JOIN operator_questions c ON c.id = l.canonical_question_id
                JOIN tasks p ON p.id =
                    json_extract(COALESCE(l.question_json, c.question_json), '$.answer_type.work_item_id')
                WHERE l.work_item_id = tasks.id AND l.status = 'open' AND c.status = 'open'
                  AND json_extract(COALESCE(l.question_json, c.question_json), '$.answer_type.kind')
                      = 'link_prerequisite_task'
                  AND p.status = 'done' AND p.deleted_at IS NULL)
    )";

/// A request to wait on a task that has since finished needs no decision any
/// more. Record the edge it asked for, so the dependency path closes the
/// question and resumes the item.
pub(crate) fn link_finished_prerequisites(conn: &Connection, item: &str, now: &str) -> Result<()> {
    if !honored(conn)? {
        return Ok(());
    }
    let finished: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT p.id FROM (
                 SELECT question_json FROM operator_questions
                 WHERE work_item_id = ?1 AND status IN ('open', 'pending_gatekeeper')
                 UNION ALL
                 SELECT COALESCE(l.question_json, c.question_json) FROM operator_question_links l
                 JOIN operator_questions c ON c.id = l.canonical_question_id
                 WHERE l.work_item_id = ?1 AND l.status = 'open' AND c.status = 'open'
             ) waiting
             JOIN tasks p ON p.id = json_extract(waiting.question_json, '$.answer_type.work_item_id')
             WHERE json_extract(waiting.question_json, '$.answer_type.kind') = 'link_prerequisite_task'
               AND p.status = 'done' AND p.deleted_at IS NULL",
        )?;
        stmt.query_map([item], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for prerequisite in finished {
        if deps::would_create_cycle(conn, item, &prerequisite)? {
            continue;
        }
        if let Err(err) =
            crate::dep_helpers::insert_validated_dependency_edge(conn, item, &prerequisite, RELATION_BLOCKS, now)
        {
            tracing::warn!(
                work_item_id = item,
                prerequisite_id = %prerequisite,
                ?err,
                "could not record the finished prerequisite a worker asked to wait for; the question stays open",
            );
        }
    }
    Ok(())
}

/// Whether `execution_id` has a blocker or escalation nobody has resolved.
pub(crate) fn holds_worker_signal(conn: &Connection, execution_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM work_attention_items
                        WHERE execution_id = ?1 AND status = 'open' AND kind IN (?2, ?3))",
        params![
            execution_id,
            WORKER_ESCALATION_ATTENTION_KIND,
            WORKER_BLOCKED_ATTENTION_KIND
        ],
        |row| row.get(0),
    )?)
}

impl WorkDb {
    /// Live executions with an open blocker or escalation.
    pub fn executions_held_by_worker_signal(&self) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT a.execution_id FROM work_attention_items a
             JOIN work_executions e ON e.id = a.execution_id
             WHERE a.status = 'open' AND a.kind IN (?1, ?2)
               AND e.status IN ('running', 'waiting_human')
             ORDER BY a.execution_id",
        )?;
        let rows = stmt.query_map(
            params![WORKER_ESCALATION_ATTENTION_KIND, WORKER_BLOCKED_ATTENTION_KIND],
            |row| row.get(0),
        )?;
        collect_rows(rows)
    }
}
