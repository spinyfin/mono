//! Retire evaluations atomically when their question is withdrawn.
use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION_ID: &str = "20261207_0028_gatekeeper_question_withdrawal";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    // Live and one-shot repair only terminalize still-active evaluations.
    // Passthrough rows whose question later withdraws (including fail-open
    // when the task cannot hold an open card) keep their passthrough
    // disposition so they remain in the Bypassed / degraded-passthrough
    // counts. Human dismissal (`dismissed`) is `superseded_by_operator` via
    // `gatekeeper_operator_question_edit`; this trigger must not overwrite it.
    // Historical passthrough rows with a withdrawn question cannot be told
    // apart from those genuine bypasses, so the backfill leaves them alone.
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS gatekeeper_question_withdrawn;
         CREATE TRIGGER gatekeeper_question_withdrawn
         AFTER UPDATE OF status, gatekeeper_event_id ON operator_questions
         WHEN NEW.status = 'withdrawn'
           AND NEW.withdrawn_reason IS NOT 'gatekeeper_replaced'
           AND NEW.withdrawn_reason IS NOT 'dismissed'
         BEGIN
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'question_withdrawn',
               decision_summary = 'question withdrawn: ' || COALESCE(NEW.withdrawn_reason, 'unknown reason'),
               resolved_at = strftime('%s', 'now')
           WHERE operator_question_id = NEW.id
             AND state IN ('queued', 'evaluating');
         END;
         UPDATE gatekeeper_events
         SET state = 'resolved', disposition = 'question_withdrawn',
             decision_summary = 'question withdrawn: ' || (
                 SELECT COALESCE(q.withdrawn_reason, 'unknown reason')
                 FROM operator_questions q WHERE q.id = gatekeeper_events.operator_question_id),
             resolved_at = COALESCE(resolved_at, strftime('%s', 'now'))
         WHERE state IN ('queued', 'evaluating')
           AND EXISTS (SELECT 1 FROM operator_questions q
                       WHERE q.id = gatekeeper_events.operator_question_id AND q.status = 'withdrawn'
                         AND q.withdrawn_reason IS NOT 'gatekeeper_replaced'
                         AND q.withdrawn_reason IS NOT 'dismissed');",
    )?;
    // A matching link is an answer, not an unrelated human override. Let the
    // edge's normal question-resolution path terminalize that event as answered.
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS gatekeeper_operator_dep_insert;
         CREATE TRIGGER gatekeeper_operator_dep_insert
         AFTER INSERT ON work_item_dependencies
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))
         BEGIN
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')
           WHERE state IN ('queued', 'evaluating')
             AND (
               work_item_id IN (NEW.dependent_id, NEW.prerequisite_id)
               OR id IN (
                 SELECT gatekeeper_event_id FROM gatekeeper_actions
                 WHERE target_id IN (NEW.dependent_id, NEW.prerequisite_id)
               )
             )
             AND NOT EXISTS (
               SELECT 1 FROM operator_questions q
               WHERE q.id = gatekeeper_events.operator_question_id
                 AND q.work_item_id = NEW.dependent_id
                 AND q.status = 'pending_gatekeeper' AND NEW.relation = 'blocks'
                 AND json_extract(q.question_json, '$.answer_type.kind') = 'link_prerequisite_task'
                 AND json_extract(q.question_json, '$.answer_type.work_item_id') = NEW.prerequisite_id
             );
         END;",
    )?;
    Ok(())
}
