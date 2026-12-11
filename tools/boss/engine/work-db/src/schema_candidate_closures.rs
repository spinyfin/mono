use super::*;

pub(crate) const MIGRATION_ID: &str = "20261211_2022_candidate_closures";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "candidate_tasks", "closure_reason")? {
        conn.execute_batch(
            "ALTER TABLE candidate_tasks ADD COLUMN closure_reason TEXT
                 CHECK(closure_reason IN ('duplicate_task', 'origins_deleted', 'product_archived'));
             ALTER TABLE candidate_tasks ADD COLUMN duplicate_task_id TEXT REFERENCES tasks(id);",
        )?;
    }
    // Triggers keep closure atomic even for cascaded tombstones and alternative
    // writers. Origins remain stored for provenance after their task is deleted.
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS candidate_origin_deleted
         AFTER UPDATE OF deleted_at ON tasks
         WHEN NEW.deleted_at IS NOT NULL AND OLD.deleted_at IS NULL BEGIN
             UPDATE candidate_tasks SET closure_reason = 'origins_deleted', updated_at = NEW.updated_at
             WHERE state IN ('unreviewed', 'kept') AND closure_reason IS NULL
             AND id IN (SELECT candidate_id FROM candidate_origins WHERE work_item_id = NEW.id)
             AND NOT EXISTS (
                 SELECT 1 FROM candidate_origins o JOIN tasks t ON t.id = o.work_item_id
                 WHERE o.candidate_id = candidate_tasks.id AND t.deleted_at IS NULL
             );
         END;
         CREATE TRIGGER IF NOT EXISTS candidate_product_archived
         AFTER UPDATE OF status ON products WHEN NEW.status = 'archived' BEGIN
             UPDATE candidate_tasks SET closure_reason = 'product_archived', updated_at = NEW.updated_at
             WHERE product_id = NEW.id AND state IN ('unreviewed', 'kept') AND closure_reason IS NULL;
         END;",
    )?;
    Ok(())
}
