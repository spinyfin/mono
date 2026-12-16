//! Shared runtime policy for owner-question placement in both board views.
use crate::{Connection, Result, TransactionBehavior, WorkDb};

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'owner_question_placement'), 1)",
        [],
        |row| row.get(0),
    )?)
}

impl WorkDb {
    /// Mirror the kill switch and invalidate retained board projections in
    /// the same transaction, so toggling it requires no task edit or restart.
    pub fn set_owner_question_placement(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "INSERT INTO metadata(key, value) VALUES ('owner_question_placement', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value != excluded.value",
            [if enabled { "true" } else { "false" }],
        )?;
        if changed != 0 {
            tx.execute("INSERT INTO board_changes(source) VALUES ('metadata')", [])?;
        }
        tx.commit()?;
        Ok(())
    }
}
