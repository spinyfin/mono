//! Occurrence times missing from the rows used by work-item history.
//!
//! These are recording-only changes: they do not alter lifecycle decisions.
//! Triggers cover bulk/recovery writers as well as normal completion helpers.
use anyhow::Result;
use rusqlite::Connection;

pub(super) const MIGRATION_ID: &str = "20261215_0535_work_item_history_timestamps";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    for (table, column) in [
        ("tasks", "revision_delivered_at"),
        ("operator_questions", "withdrawn_at"),
        ("work_executions", "pr_head_recorded_at"),
    ] {
        if !crate::schema_init::table_has_column(conn, table, column)? {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT"))?;
        }
    }
    // A completed delivery execution, a first transition into review/done,
    // or a completion unrelated to settling review is evidence of delivery.
    // Do this before installing recorders: migration time is never event time.
    conn.execute_batch(
        "UPDATE tasks SET revision_delivered_at = COALESCE(
            (SELECT COALESCE(NULLIF(e.run_done_declared_at, ''), NULLIF(e.finished_at, ''))
             FROM work_executions e
             WHERE (e.owner_task_id = tasks.id OR (e.owner_task_id IS NULL AND e.work_item_id = tasks.id))
               AND e.kind = 'revision_implementation' AND e.run_done_outcome = 'delivered'
               AND e.status = 'completed'
               AND COALESCE(NULLIF(e.run_done_declared_at, ''), NULLIF(e.finished_at, '')) IS NOT NULL
             ORDER BY e.created_at, e.id LIMIT 1),
            (SELECT a.changed_at FROM task_status_audit a
             WHERE a.work_item_id = tasks.id AND a.property = 'status'
               AND a.new_value IN ('in_review', 'done') AND a.old_value IS NOT NULL
               AND a.old_value NOT IN ('in_review', 'done')
               AND a.basis != 'unknown_legacy' AND a.age_is_lower_bound = 0
             ORDER BY a.id LIMIT 1),
            CASE WHEN status IN ('in_review', 'done') AND NOT EXISTS (
                SELECT 1 FROM task_status_audit a WHERE a.work_item_id = tasks.id
                  AND a.property = 'status' AND a.old_value = 'in_review' AND a.new_value = 'done')
                THEN NULLIF(completed_at, '') END)
         WHERE kind = 'revision' AND revision_delivered_at IS NULL;",
    )?;
    // There is no reliable old withdrawal timestamp. In particular a
    // gatekeeper's resolved_at can be a later repair, and answered_at can
    // describe an earlier answer. Leave those withdrawals unknown.
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS history_question_withdrawn
         AFTER UPDATE OF status ON operator_questions
         WHEN NEW.status = 'withdrawn' AND OLD.status != 'withdrawn'
         BEGIN
           UPDATE operator_questions SET withdrawn_at = strftime('%s','now') WHERE id = NEW.id;
         END;
         CREATE TRIGGER IF NOT EXISTS history_question_insert_withdrawn
         AFTER INSERT ON operator_questions
         WHEN NEW.status = 'withdrawn' AND NEW.withdrawn_at IS NULL
         BEGIN
           UPDATE operator_questions SET withdrawn_at = strftime('%s','now') WHERE id = NEW.id;
         END;
         CREATE TRIGGER IF NOT EXISTS history_revision_delivered
         AFTER UPDATE OF status ON tasks
         WHEN NEW.kind = 'revision' AND NEW.status IN ('in_review', 'done')
           AND OLD.status NOT IN ('in_review', 'done') AND NEW.revision_delivered_at IS NULL
         BEGIN
           UPDATE tasks SET revision_delivered_at = strftime('%s','now') WHERE id = NEW.id;
         END;
         CREATE TRIGGER IF NOT EXISTS history_revision_insert_delivered
         AFTER INSERT ON tasks
         WHEN NEW.kind = 'revision' AND NEW.status IN ('in_review', 'done')
           AND NEW.revision_delivered_at IS NULL
         BEGIN
           UPDATE tasks SET revision_delivered_at = COALESCE(NEW.completed_at, strftime('%s','now'))
           WHERE id = NEW.id;
         END;
         CREATE TRIGGER IF NOT EXISTS history_execution_head_observed
         AFTER UPDATE OF pr_head_after, revision_stop_contributed_head ON work_executions
         WHEN NULLIF(COALESCE(NEW.revision_stop_contributed_head, NEW.pr_head_after), '') IS NOT NULL
           AND COALESCE(NEW.revision_stop_contributed_head, NEW.pr_head_after)
               IS NOT COALESCE(OLD.revision_stop_contributed_head, OLD.pr_head_after)
         BEGIN
           UPDATE work_executions SET pr_head_recorded_at = strftime('%s','now') WHERE id = NEW.id;
         END;
         CREATE TRIGGER IF NOT EXISTS history_execution_insert_head
         AFTER INSERT ON work_executions
         WHEN NULLIF(COALESCE(NEW.revision_stop_contributed_head, NEW.pr_head_after), '') IS NOT NULL
           AND NEW.pr_head_recorded_at IS NULL
         BEGIN
           UPDATE work_executions SET pr_head_recorded_at = strftime('%s','now') WHERE id = NEW.id;
         END;
         DROP TRIGGER IF EXISTS history_revision_declared_delivered;",
    )?;
    Ok(())
}

#[cfg(test)]
#[path = "work_item_history_timestamp_tests.rs"]
mod tests;
