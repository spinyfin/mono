//! Which executions the orphan-redispatch churn guard ignores because they
//! ended in an accepted over-limit split.
//!
//! A worker that splits an over-limit change ends its run as `failed`, but the
//! run made progress: it created the first pull request as a prerequisite. The
//! split is recorded here, and the churn counts skip the run for as long as
//! that prerequisite is open or once it has completed. A prerequisite that is
//! archived or deleted without ever completing makes the run count again.

use super::*;

pub(crate) const MIGRATION_ID: &str = "20261217_2352_execution_split_prerequisites";

/// `metadata` key mirroring the `churn_guard_ignores_accepted_splits` feature
/// flag. Missing means on.
const ENABLED_KEY: &str = "churn_guard_ignores_accepted_splits";

/// SQL condition on `work_executions` rows that drops the exempt ones.
const EXCLUDE_ACCEPTED_SPLITS: &str = "
    AND NOT EXISTS (
        SELECT 1 FROM execution_split_prerequisites split
          JOIN tasks prerequisite ON prerequisite.id = split.prerequisite_task_id
         WHERE split.execution_id = work_executions.id
           AND ((prerequisite.deleted_at IS NULL AND prerequisite.status <> 'archived')
                OR prerequisite.status = 'done'
                OR EXISTS (SELECT 1 FROM task_status_audit audit
                            WHERE audit.work_item_id = prerequisite.id
                              AND audit.property = 'status'
                              AND audit.new_value = 'done')))";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS execution_split_prerequisites (
            execution_id TEXT PRIMARY KEY,
            prerequisite_task_id TEXT NOT NULL,
            recorded_at TEXT NOT NULL
        );",
    )?;
    Ok(())
}

/// Record that `execution_id` ended in a split waiting on
/// `prerequisite_task_id`. Recorded whether or not the flag is on, so turning
/// it back on covers splits made while it was off.
pub(crate) fn record_in_tx(conn: &Connection, execution_id: &str, prerequisite_task_id: &str, now: &str) -> Result<()> {
    if execution_id.is_empty() {
        return Ok(());
    }
    conn.execute(
        "INSERT OR IGNORE INTO execution_split_prerequisites (execution_id, prerequisite_task_id, recorded_at)
         VALUES (?1, ?2, ?3)",
        params![execution_id, prerequisite_task_id, now],
    )?;
    Ok(())
}

/// The condition to append to a churn count's `WHERE` clause; empty when the
/// flag is off.
pub(crate) fn exclusion_clause(conn: &Connection) -> Result<&'static str> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [ENABLED_KEY], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(if value.as_deref() == Some("false") {
        ""
    } else {
        EXCLUDE_ACCEPTED_SPLITS
    })
}

impl WorkDb {
    /// Mirror the `churn_guard_ignores_accepted_splits` flag into the database.
    pub fn set_churn_guard_ignores_accepted_splits(&self, enabled: bool) -> Result<()> {
        self.set_metadata(ENABLED_KEY, &enabled.to_string())
    }
}

#[cfg(test)]
#[path = "churn_split_exemption_tests.rs"]
mod tests;
