//! Run-start facts and the independent, moving Stop/nudge comparison head.
use crate::schema_init::table_has_column;
use crate::*;

pub(crate) const MIGRATION_ID: &str = "20270102_0341_execution_pr_head_baselines";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !table_has_column(conn, "work_executions", "pr_head_nudge_baseline")? {
        conn.execute_batch(
            "ALTER TABLE work_executions ADD COLUMN pr_head_nudge_baseline TEXT;
             ALTER TABLE work_executions ADD COLUMN pr_head_start_pinned INTEGER NOT NULL DEFAULT 0;
             UPDATE work_executions SET pr_head_start_pinned = 1
                 WHERE stop_seen != 0 OR status IN ('completed', 'waiting_review', 'waiting_merge');
             UPDATE work_executions SET pr_head_nudge_baseline = pr_head_before
                 WHERE pr_head_baseline_absorbed != 0;",
        )?;
    }
    // A start timestamp can belong to a failed spawn, so it cannot pin a
    // provisional snapshot on upgrade. Launch and Stop pin active runs.
    // Old absorbed records stay untrusted. Their original start cannot be
    // reconstructed from their final head or the time of a push.
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS execution_pr_start_immutable
         BEFORE UPDATE OF pr_head_before ON work_executions
         WHEN OLD.pr_head_start_pinned != 0 AND OLD.pr_head_before IS NOT NEW.pr_head_before
         BEGIN SELECT RAISE(ABORT, 'execution starting commit is immutable'); END;
         CREATE TRIGGER IF NOT EXISTS execution_pr_start_cannot_unpin
         BEFORE UPDATE OF pr_head_start_pinned ON work_executions
         WHEN OLD.pr_head_start_pinned != 0 AND NEW.pr_head_start_pinned = 0
         BEGIN SELECT RAISE(ABORT, 'execution starting commit cannot be unpinned'); END;",
    )?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Pre-start retries may discard their provisional snapshot. Once the
    /// worker starts, even a missing snapshot is an immutable fact.
    pub fn clear_execution_pr_head_before(&self, execution_id: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<String> = tx.query_row(
            "SELECT pr_head_before FROM work_executions WHERE id = ?1",
            [execution_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "UPDATE work_executions SET pr_head_before = NULL WHERE id = ?1",
            [execution_id],
        )?;
        tx.commit()?;
        if old.is_some() {
            tracing::info!(execution_id, old_head = ?old, new_head = ?Option::<String>::None,
                reason = "pre_start_retry", "execution PR baseline changed");
        }
        Ok(())
    }

    /// Write a starting snapshot once. The pre-start retry path must explicitly
    /// clear its provisional snapshot; Stop handling must never use this setter.
    pub fn set_execution_pr_head_before(&self, execution_id: &str, sha: &str) -> Result<()> {
        anyhow::ensure!(!sha.trim().is_empty(), "starting commit must be non-empty");
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<String> = tx.query_row(
            "SELECT pr_head_before FROM work_executions WHERE id = ?1",
            [execution_id],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            old.as_deref().is_none_or(|old| old == sha),
            "execution starting commit already recorded"
        );
        if old.is_none() {
            tx.execute(
                "UPDATE work_executions SET pr_head_before = ?2 WHERE id = ?1",
                params![execution_id, sha],
            )?;
        }
        tx.commit()?;
        if old.is_none() {
            tracing::info!(execution_id, old_head = ?old, new_head = sha,
                reason = "start_snapshot", "execution PR baseline changed");
        }
        Ok(())
    }

    /// Freeze the successful pre-start attempt's snapshot before the worker can
    /// publish. Kept separate from snapshotting so failed launch retries retain
    /// their existing fresh-snapshot behavior.
    pub fn pin_execution_pr_head_before(&self, execution_id: &str) -> Result<()> {
        let changed = self.connect()?.execute(
            "UPDATE work_executions SET pr_head_start_pinned = 1 WHERE id = ?1",
            [execution_id],
        )?;
        anyhow::ensure!(changed == 1, "unknown execution: {execution_id}");
        Ok(())
    }

    pub fn execution_pr_head_start_pinned(&self, execution_id: &str) -> Result<bool> {
        let pinned: Option<i64> = self.query_opt(
            "SELECT pr_head_start_pinned FROM work_executions WHERE id = ?1",
            [execution_id],
            |row| row.get(0),
        )?;
        Ok(pinned.unwrap_or(0) != 0)
    }

    /// Stop's moving comparison point, never used as merge authorship evidence.
    pub fn execution_pr_nudge_baseline(&self, execution_id: &str) -> Result<Option<String>> {
        Ok(self.connect()?.query_row(
            "SELECT COALESCE(pr_head_nudge_baseline, pr_head_before) FROM work_executions WHERE id = ?1",
            [execution_id],
            |row| row.get(0),
        )?)
    }

    /// Atomically remember unattributed movement and taint the run's repair
    /// evidence. No later own push can hide that someone else moved the head.
    pub fn absorb_execution_pr_nudge_baseline(&self, execution_id: &str, sha: &str) -> Result<()> {
        anyhow::ensure!(!sha.trim().is_empty(), "nudge baseline must be non-empty");
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<String> = tx.query_row(
            "SELECT COALESCE(pr_head_nudge_baseline, pr_head_before) FROM work_executions WHERE id = ?1",
            [execution_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "UPDATE work_executions SET pr_head_nudge_baseline = ?2, pr_head_baseline_absorbed = 1 WHERE id = ?1",
            params![execution_id, sha],
        )?;
        tx.commit()?;
        if old.as_deref() != Some(sha) {
            tracing::info!(execution_id, old_head = ?old, new_head = sha,
                reason = "unattributed_head_movement", "execution PR nudge baseline changed");
        }
        Ok(())
    }
}
