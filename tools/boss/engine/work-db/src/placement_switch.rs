//! Shared keyed runtime kill-switch helper for board placement policies.
use crate::{Connection, Result, TransactionBehavior, WorkDb};

pub(crate) fn enabled(conn: &Connection, key: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = ?1), 1)",
        [key],
        |row| row.get(0),
    )?)
}

/// Mirror a placement kill switch and invalidate retained board projections in
/// the same transaction, so toggling it requires no task edit or restart.
pub(crate) fn set(db: &WorkDb, key: &str, enabled: bool) -> Result<()> {
    let mut conn = db.connect()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "INSERT INTO metadata(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value != excluded.value",
        [key, if enabled { "true" } else { "false" }],
    )?;
    if changed != 0 {
        tx.execute("INSERT INTO board_changes(source) VALUES ('metadata')", [])?;
    }
    tx.commit()?;
    Ok(())
}
