use super::*;

pub(crate) const MIGRATION_ID: &str = "20261223_1015_coordinator_history_instance_id";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "coordinator_history_sessions", "instance_id")? {
        conn.execute_batch(
            "ALTER TABLE coordinator_history_sessions
                ADD COLUMN instance_id TEXT NOT NULL DEFAULT 'main';
             CREATE INDEX IF NOT EXISTS idx_coord_hist_sessions_instance
                ON coordinator_history_sessions(instance_id, started_at DESC);",
        )?;
    }
    Ok(())
}
