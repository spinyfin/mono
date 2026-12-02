//! An explicit start that found no worker slot free waits its turn here.
//!
//! A card moved to Doing normally takes a slot at once, growing its pool up
//! to the hard cap. When the pool is already there the start is queued: the
//! move commits exactly as an admitted one does, and the execution goes back
//! to `ready` carrying `explicit_start_queued`, so the drain starts it in the
//! first slot that frees instead of holding it behind the interactive
//! concurrency cap an admitted start would have skipped. The marker changes
//! nothing else: a dispatch pause still holds the row. Recorded launch intent
//! already places the row inside any focus set. The wait reason is
//! `explicit_start_queued` ("waiting for a worker slot").
use anyhow::Result;
use rusqlite::{Connection, TransactionBehavior, params};

use super::*;

pub(super) const MIGRATION_ID: &str = "20261201_2300_explicit_start_queue";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    if !super::schema_init::table_has_column(conn, "work_executions", "explicit_start_queued")? {
        conn.execute_batch("ALTER TABLE work_executions ADD COLUMN explicit_start_queued INTEGER NOT NULL DEFAULT 0")?;
    }
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Accept a board launch that has no worker slot to take: commit the move
    /// to `active`, the explicit-start effects and the launch intent exactly
    /// as [`Self::commit_board_launch`] does, and in the same transaction
    /// hand the claimed execution back to the queue as `ready`, marked as a
    /// queued explicit start and waiting for `wait_reason`.
    ///
    /// Errors, changing nothing, when the execution is no longer `claimed`.
    pub fn queue_board_launch(
        &self,
        input: RequestExecutionInput,
        execution_id: &str,
        wait_reason: &str,
    ) -> Result<WorkExecution> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        self.commit_board_launch_in_tx(&tx, &mut pending, input, execution_id)?;
        let queued = tx.execute(
            "UPDATE work_executions
             SET status = 'ready',
                 explicit_start_queued = 1,
                 dispatch_wait_reason = ?2,
                 dispatch_wait_since = ?3,
                 dispatch_wait_blocker_id = NULL
             WHERE id = ?1 AND status = 'claimed'",
            params![execution_id, wait_reason, now_string()],
        )?;
        anyhow::ensure!(
            queued == 1,
            "execution {execution_id} left claimed status before its start could be queued"
        );
        let execution = query_execution(&tx, execution_id)?
            .ok_or_else(|| anyhow::anyhow!("execution {execution_id} disappeared while queueing its start"))?;
        stage_execution_status_changed(&mut pending, &execution);
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(execution)
    }

    /// Ready executions queued by an explicit start that found its pool full.
    pub fn explicit_start_queued_ready_execution_ids(&self) -> Result<std::collections::HashSet<String>> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare("SELECT id FROM work_executions WHERE explicit_start_queued = 1 AND status = 'ready'")?;
        let ids = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        Ok(ids)
    }
}
