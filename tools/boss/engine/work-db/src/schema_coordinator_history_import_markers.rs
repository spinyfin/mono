use super::*;

pub(crate) const MIGRATION_ID: &str = "20261228_2310_coordinator_history_import_markers";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_history_import_sources (
            source_key   TEXT PRIMARY KEY,
            fingerprint  TEXT NOT NULL,
            imported_at  INTEGER NOT NULL
        );",
    )?;
    Ok(())
}
