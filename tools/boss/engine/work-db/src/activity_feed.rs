//! Following the activity events recorded in the task status ledger, so clients
//! can be told which products to refresh.

use anyhow::Result;
use boss_activity_ledger::ActivityTarget;

use crate::WorkDb;

#[work_db_boundary::instrument]
impl WorkDb {
    /// Call `observer` for every write transaction this database commits. It
    /// runs inside SQLite's commit hook, so it must only signal.
    pub fn set_commit_observer(&self, observer: impl Fn() + Send + 'static) -> Result<()> {
        let conn = self.connect()?;
        conn.commit_hook(Some(move || {
            observer();
            false
        }));
        Ok(())
    }

    /// Where to start following activity events from.
    pub fn activity_cursor(&self) -> Result<i64> {
        let conn = self.connect()?;
        Ok(boss_activity_ledger::latest_row_id(&conn)?)
    }

    /// The work items with activity events newer than `after`, and the next
    /// cursor.
    pub fn activity_targets_after(&self, after: i64) -> Result<(i64, Vec<ActivityTarget>)> {
        let conn = self.connect()?;
        Ok(boss_activity_ledger::targets_after(&conn, after)?)
    }
}
