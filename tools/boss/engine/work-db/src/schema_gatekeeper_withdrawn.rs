//! Automatically finalize active gatekeeper events when their pending worker
//! question is withdrawn or deleted outside a gatekeeper or operator action.
use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION_ID: &str = "20261206_1830_gatekeeper_withdrawn_questions";

const WITHDRAWN_QUESTION_TRIGGERS_SQL: &str = "
DROP TRIGGER IF EXISTS gatekeeper_pending_question_withdrawn;
CREATE TRIGGER gatekeeper_pending_question_withdrawn
AFTER UPDATE OF status ON operator_questions
WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
  AND OLD.status = 'pending_gatekeeper'
  AND NEW.status = 'withdrawn'
  AND COALESCE(NEW.withdrawn_reason, '') NOT IN (
    'dismissed',
    'task_deleted',
    'status_edited',
    'reason_edited'
  )
  AND NOT EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))
BEGIN
  UPDATE gatekeeper_events
  SET state = 'resolved',
      disposition = 'question_withdrawn',
      decision_summary = 'question withdrawn: ' || COALESCE(NULLIF(NEW.withdrawn_reason, ''), 'unknown'),
      resolved_at = strftime('%s', 'now')
  WHERE state IN ('queued', 'evaluating')
    AND (
      operator_question_id = NEW.id
      OR (NEW.gatekeeper_event_id IS NOT NULL AND id = NEW.gatekeeper_event_id)
    );
  UPDATE tasks
  SET blocked_reason = CASE
    WHEN EXISTS (SELECT 1 FROM operator_questions WHERE work_item_id = NEW.work_item_id AND status = 'open')
    THEN 'awaiting_operator_answer' ELSE 'worker_failed' END
  WHERE id = NEW.work_item_id
    AND status = 'blocked'
    AND blocked_reason = 'awaiting_gatekeeper'
    AND deleted_at IS NULL
    AND NOT EXISTS (
      SELECT 1 FROM gatekeeper_events
      WHERE work_item_id = NEW.work_item_id AND state IN ('queued', 'evaluating')
    );
END;

DROP TRIGGER IF EXISTS gatekeeper_pending_question_deleted;
CREATE TRIGGER gatekeeper_pending_question_deleted
AFTER DELETE ON operator_questions
WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
BEGIN
  UPDATE gatekeeper_events
  SET state = 'resolved',
      disposition = 'question_withdrawn',
      decision_summary = 'question withdrawn: deleted',
      resolved_at = strftime('%s', 'now')
  WHERE state IN ('queued', 'evaluating')
    AND (
      operator_question_id = OLD.id
      OR (OLD.gatekeeper_event_id IS NOT NULL AND id = OLD.gatekeeper_event_id)
    );
  UPDATE tasks
  SET blocked_reason = CASE
    WHEN EXISTS (SELECT 1 FROM operator_questions WHERE work_item_id = OLD.work_item_id AND status = 'open')
    THEN 'awaiting_operator_answer' ELSE 'worker_failed' END
  WHERE id = OLD.work_item_id
    AND status = 'blocked'
    AND blocked_reason = 'awaiting_gatekeeper'
    AND deleted_at IS NULL
    AND NOT EXISTS (
      SELECT 1 FROM gatekeeper_events
      WHERE work_item_id = OLD.work_item_id AND state IN ('queued', 'evaluating')
    );
END;
";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(WITHDRAWN_QUESTION_TRIGGERS_SQL)?;
    conn.execute_batch(
        "UPDATE gatekeeper_events
         SET state = 'resolved',
             disposition = 'question_withdrawn',
             decision_summary = 'question withdrawn: ' || COALESCE(
               (SELECT NULLIF(q.withdrawn_reason, '') FROM operator_questions q WHERE q.id = gatekeeper_events.operator_question_id),
               CASE
                 WHEN EXISTS (SELECT 1 FROM operator_questions q WHERE q.id = gatekeeper_events.operator_question_id)
                 THEN 'unknown'
                 ELSE 'missing'
               END
             ),
             resolved_at = COALESCE(resolved_at, strftime('%s', 'now'))
         WHERE state IN ('queued', 'evaluating')
           AND operator_question_id IS NOT NULL
           AND (
             NOT EXISTS (SELECT 1 FROM operator_questions q WHERE q.id = gatekeeper_events.operator_question_id)
             OR EXISTS (
               SELECT 1 FROM operator_questions q
               WHERE q.id = gatekeeper_events.operator_question_id
                 AND q.status = 'withdrawn'
             )
           );",
    )?;
    crate::task_status_audit::execute(
        conn,
        "gatekeeper_question_withdrawn_migration",
        boss_protocol::LAST_STATUS_ACTOR_ENGINE,
        "UPDATE tasks
         SET blocked_reason = CASE
           WHEN EXISTS (SELECT 1 FROM operator_questions WHERE work_item_id = tasks.id AND status = 'open')
           THEN 'awaiting_operator_answer' ELSE 'worker_failed' END
         WHERE status = 'blocked'
           AND blocked_reason = 'awaiting_gatekeeper'
           AND deleted_at IS NULL
           AND NOT EXISTS (
             SELECT 1 FROM gatekeeper_events
             WHERE work_item_id = tasks.id AND state IN ('queued', 'evaluating')
           )",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn drop_for_upgrade_test(conn: &Connection) {
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS gatekeeper_pending_question_withdrawn;
         DROP TRIGGER IF EXISTS gatekeeper_pending_question_deleted;",
    )
    .unwrap();
    conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
        .unwrap();
}
