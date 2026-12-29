//! Reconciliation diagnostics belong to the durable audit ledger, never the brief.
use super::*;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record the complete reconciliation narrative for operator inspection via
    /// `list_task_field_audit`. This does not mutate the item or its timestamps.
    pub fn record_reconcile_audit(&self, work_item_id: &str, epoch: i64, detail: &str) -> Result<()> {
        self.get_work_item(work_item_id)?;
        let conn = self.connect()?;
        insert(&conn, work_item_id, epoch, detail, "reconciler")
    }
}

fn insert(conn: &Connection, id: &str, epoch: i64, detail: &str, basis: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO task_status_audit
            (work_item_id, property, actor, changed_at, basis, detail)
         VALUES (?1, ?2, 'engine', ?3, ?4, ?5)",
        params![id, RECONCILIATION_PROPERTY, epoch.to_string(), basis, detail],
    )?;
    Ok(())
}
