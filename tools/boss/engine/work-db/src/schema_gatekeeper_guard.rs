//! Keep operator overrides and gatekeeper transactions distinct, including
//! edits occurring within the same clock second as event creation.
use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION_ID: &str = "20261204_0800_gatekeeper_mutation_context";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS gatekeeper_mutation_context (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            event_id TEXT NOT NULL REFERENCES gatekeeper_events(id)
        );",
    )?;
    // Preserve each installed trigger's withdrawal semantics; only an engine
    // transaction carrying this context may suppress its override detection.
    for name in ["gatekeeper_events_task_override", "operator_questions_task_override"] {
        let sql: String = conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = ?1",
            [name],
            |row| row.get(0),
        )?;
        if sql.contains("gatekeeper_mutation_context") {
            continue;
        }
        let (head, tail) = sql
            .split_once("WHEN ")
            .ok_or_else(|| anyhow::anyhow!("missing trigger condition: {name}"))?;
        let (condition, body) = tail
            .split_once("BEGIN")
            .ok_or_else(|| anyhow::anyhow!("missing trigger body: {name}"))?;
        conn.execute_batch(&format!(
            "DROP TRIGGER {name}; {head}WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context) AND ({condition}) BEGIN{body}"
        ))?;
    }
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS gatekeeper_operator_edit;
         CREATE TRIGGER gatekeeper_operator_edit
         AFTER UPDATE ON tasks
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))
         BEGIN
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')
           WHERE state IN ('queued', 'evaluating')
             AND (work_item_id = NEW.id OR id IN (
                 SELECT gatekeeper_event_id FROM gatekeeper_actions WHERE target_id = NEW.id));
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
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS gatekeeper_operator_edit;
        DROP TRIGGER IF EXISTS gatekeeper_superseded_pending_question;",
    )
    .unwrap();
    conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
        .unwrap();
}
