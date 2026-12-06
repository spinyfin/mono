//! Keep operator overrides and gatekeeper transactions distinct, including
//! edits occurring within the same clock second as event creation.
use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION_ID: &str = "20261204_0800_gatekeeper_mutation_context";

const EXEMPTED_TASK_OVERRIDE_TRIGGERS_SQL: &str = "
DROP TRIGGER IF EXISTS operator_questions_task_override;
CREATE TRIGGER operator_questions_task_override
AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
  AND (
    NEW.deleted_at IS NOT OLD.deleted_at
    OR NEW.status IS NOT OLD.status
    OR NEW.blocked_reason IS NOT OLD.blocked_reason
  )
BEGIN
    UPDATE operator_questions
    SET status = 'withdrawn', withdrawn_reason = CASE
        WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'
        WHEN NEW.status != 'blocked' THEN 'status_edited'
        ELSE 'reason_edited' END
    WHERE work_item_id = NEW.id
      AND status IN ('open', 'pending_gatekeeper')
      AND (NEW.deleted_at IS NOT NULL
        OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
        OR (NEW.blocked_reason IS NOT OLD.blocked_reason
            AND ((status = 'open' AND NEW.blocked_reason IS NOT 'awaiting_operator_answer')
              OR (status = 'pending_gatekeeper' AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'))));
END;

DROP TRIGGER IF EXISTS gatekeeper_events_task_override;
CREATE TRIGGER gatekeeper_events_task_override
AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
  AND (
    NEW.deleted_at IS NOT OLD.deleted_at
    OR NEW.status IS NOT OLD.status
    OR NEW.blocked_reason IS NOT OLD.blocked_reason
  )
BEGIN
    UPDATE gatekeeper_events
    SET state = 'resolved',
        disposition = 'superseded_by_operator',
        resolved_at = strftime('%s', 'now')
    WHERE work_item_id = NEW.id
      AND state IN ('queued', 'evaluating')
      AND (NEW.deleted_at IS NOT NULL
        OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
        OR (NEW.blocked_reason IS NOT OLD.blocked_reason
            AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'));
END;
";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS gatekeeper_mutation_context (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            event_id TEXT NOT NULL REFERENCES gatekeeper_events(id)
        );
        CREATE TABLE IF NOT EXISTS gatekeeper_event_operator_edits (
            gatekeeper_event_id TEXT NOT NULL REFERENCES gatekeeper_events(id),
            work_item_id TEXT NOT NULL,
            PRIMARY KEY (gatekeeper_event_id, work_item_id)
        );",
    )?;
    conn.execute_batch(EXEMPTED_TASK_OVERRIDE_TRIGGERS_SQL)?;
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS gatekeeper_operator_edit;
         CREATE TRIGGER gatekeeper_operator_edit
         AFTER UPDATE ON tasks
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))
         BEGIN
           INSERT OR IGNORE INTO gatekeeper_event_operator_edits (gatekeeper_event_id, work_item_id)
           SELECT id, NEW.id FROM gatekeeper_events WHERE state IN ('queued', 'evaluating');
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')
           WHERE state IN ('queued', 'evaluating')
             AND (
               work_item_id = NEW.id
               OR id IN (SELECT gatekeeper_event_id FROM gatekeeper_actions WHERE target_id = NEW.id)
             );
         END;
         DROP TRIGGER IF EXISTS gatekeeper_operator_question_edit;
         CREATE TRIGGER gatekeeper_operator_question_edit
         AFTER UPDATE OF status ON operator_questions
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND OLD.status IS NOT NEW.status
           AND (
             NEW.answered_by IN ('human', 'boss')
             OR (NEW.status = 'withdrawn' AND NEW.withdrawn_reason = 'dismissed')
             OR EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))
           )
         BEGIN
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')
           WHERE state IN ('queued', 'evaluating')
             AND (
               work_item_id = NEW.work_item_id
               OR (NEW.gatekeeper_event_id IS NOT NULL AND id = NEW.gatekeeper_event_id)
               OR id IN (SELECT gatekeeper_event_id FROM gatekeeper_actions WHERE target_id = NEW.work_item_id)
             );
         END;
         DROP TRIGGER IF EXISTS gatekeeper_operator_dep_insert;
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
             );
         END;
         DROP TRIGGER IF EXISTS gatekeeper_operator_dep_delete;
         CREATE TRIGGER gatekeeper_operator_dep_delete
         AFTER DELETE ON work_item_dependencies
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))
         BEGIN
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')
           WHERE state IN ('queued', 'evaluating')
             AND (
               work_item_id IN (OLD.dependent_id, OLD.prerequisite_id)
               OR id IN (
                 SELECT gatekeeper_event_id FROM gatekeeper_actions
                 WHERE target_id IN (OLD.dependent_id, OLD.prerequisite_id)
               )
             );
         END;
         DROP TRIGGER IF EXISTS gatekeeper_superseded_pending_question;
         CREATE TRIGGER gatekeeper_superseded_pending_question
         AFTER UPDATE OF disposition ON gatekeeper_events
         WHEN NEW.disposition = 'superseded_by_operator' AND OLD.disposition IS NOT NEW.disposition
         BEGIN
           UPDATE operator_questions SET status = 'open'
           WHERE gatekeeper_event_id = NEW.id AND status = 'pending_gatekeeper'
             AND EXISTS (SELECT 1 FROM tasks WHERE id = NEW.work_item_id AND status = 'blocked'
                         AND blocked_reason = 'awaiting_gatekeeper' AND deleted_at IS NULL);
           UPDATE tasks SET blocked_reason = CASE
             WHEN EXISTS (SELECT 1 FROM operator_questions WHERE gatekeeper_event_id = NEW.id AND status = 'open')
             THEN 'awaiting_operator_answer' ELSE 'worker_failed' END
           WHERE id = NEW.work_item_id AND status = 'blocked' AND blocked_reason = 'awaiting_gatekeeper'
             AND deleted_at IS NULL;
         END;",
    )?;
    Ok(())
}

/// Fixtures rebuilding the audit ledger must also remove later triggers that
/// consume it. Mark this migration pending so reopen reinstalls them.
#[cfg(test)]
pub(crate) fn drop_for_upgrade_test(conn: &Connection) {
    crate::schema_gatekeeper_withdrawn::drop_for_upgrade_test(conn);
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS gatekeeper_operator_edit;
        DROP TRIGGER IF EXISTS gatekeeper_operator_question_edit;
        DROP TRIGGER IF EXISTS gatekeeper_operator_dep_insert;
        DROP TRIGGER IF EXISTS gatekeeper_operator_dep_delete;
        DROP TRIGGER IF EXISTS gatekeeper_superseded_pending_question;",
    )
    .unwrap();
    conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
        .unwrap();
}

#[cfg(test)]
mod tests {
    #[test]
    fn bootstrap_installs_gatekeeper_mutation_context_exempted_override_triggers() {
        let db = crate::WorkDb::open_in_memory().unwrap();
        let conn = db.connect().unwrap();
        for trigger in ["gatekeeper_events_task_override", "operator_questions_task_override"] {
            let sql: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = ?1",
                    [trigger],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                sql.contains("gatekeeper_mutation_context"),
                "{trigger} missing gatekeeper_mutation_context exemption: {sql}"
            );
        }
    }
}
