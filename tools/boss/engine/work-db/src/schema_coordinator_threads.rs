use super::*;

pub(crate) const OVERRIDES_MIGRATION_ID: &str = "20261223_1800_coordinator_thread_overrides";

/// Add the manual status override and mark parent-project links that were added
/// on a work item's behalf. Existing rows cannot say who added them, so a project
/// link with a linked work item in that project is taken to be derived.
pub(super) fn migrate_overrides(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "coordinator_threads", "manual_status_line")? {
        conn.execute_batch("ALTER TABLE coordinator_threads ADD COLUMN manual_status_line TEXT")?;
    }
    if !crate::schema_init::table_has_column(conn, "coordinator_thread_links", "derived")? {
        conn.execute_batch(
            "ALTER TABLE coordinator_thread_links ADD COLUMN derived INTEGER NOT NULL DEFAULT 0;
            UPDATE coordinator_thread_links SET derived=1
                WHERE target_kind='project' AND EXISTS(
                    SELECT 1 FROM coordinator_thread_links w JOIN tasks t ON t.id=w.target_id
                    WHERE w.thread_id=coordinator_thread_links.thread_id AND w.target_kind='work_item'
                      AND t.project_id=coordinator_thread_links.target_id);",
        )?;
    }
    Ok(())
}
