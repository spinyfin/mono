//! Durable reservations keep branch updates bounded across polls and restarts.
use crate::WorkDb;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};

pub(crate) const MIGRATION_ID: &str = "20261212_1600_merge_branch_updates";

pub(crate) const WAITING_FOR_BRANCH_UPDATE_DETAIL: &str =
    "The approved branch needs an update from its base before merging.";

/// Head GitHub may update for this request: the originally approved head,
/// a continuation already marked waiting, or a head the gate re-armed
/// (GitHub auto-merge is live on `decided_head_sha`).
const ACCEPTED_UPDATE_HEAD: &str = "(approved_head_sha = ?2
             OR (reason = 'waiting_for_branch_update' AND decided_head_sha = ?2)
             OR (decided_head_sha = ?2 AND EXISTS (
                 SELECT 1 FROM github_merge_intents g
                 WHERE g.work_item_id = merge_intents.work_item_id
                   AND g.pr_url = merge_intents.pr_url
                   AND g.head_sha = ?2 AND g.status = 'active')))";

pub(super) fn migrate(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_branch_updates (
            intent_id TEXT NOT NULL REFERENCES merge_intents(id) ON DELETE CASCADE,
            head_sha TEXT NOT NULL,
            result_head TEXT,
            started_at INTEGER NOT NULL DEFAULT (unixepoch()),
            PRIMARY KEY (intent_id, head_sha)
        );",
    )?;
    Ok(())
}

impl WorkDb {
    /// Called after the existing semantic repair gate has authorized this head.
    /// Keep the original request and its update limit across the repair.
    pub fn wait_for_merge_branch_update(&self, intent_id: &str, head: &str) -> Result<bool> {
        Ok(self.connect()?.execute(
            "UPDATE merge_intents SET reason = 'waiting_for_branch_update', decided_head_sha = ?2,
                detail = ?3
             WHERE id = ?1 AND status = 'active'",
            params![intent_id, head, WAITING_FOR_BRANCH_UPDATE_DETAIL],
        )? != 0)
    }

    /// A cached observation can still name the head just updated by GitHub.
    /// Return its age so the caller waits briefly without repeating the write.
    pub fn merge_branch_update_observation_age(
        &self,
        intent_id: &str,
        before: &str,
        after: &str,
    ) -> Result<Option<i64>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT unixepoch() - started_at FROM merge_branch_updates
             WHERE intent_id = ?1 AND head_sha = ?2 AND result_head = ?3",
                params![intent_id, before, after],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Reserve before contacting GitHub. Failed or interrupted calls consume
    /// their reservation too; an uncertain response must never duplicate a write.
    pub fn reserve_merge_branch_update(&self, intent_id: &str, head: &str, detail: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let sql = format!(
            "INSERT OR IGNORE INTO merge_branch_updates (intent_id, head_sha)
             SELECT id, ?2 FROM merge_intents WHERE id = ?1 AND status = 'active'
             AND {ACCEPTED_UPDATE_HEAD}
             AND (SELECT COUNT(*) FROM merge_branch_updates WHERE intent_id = ?1) < 3"
        );
        let inserted = tx.execute(&sql, params![intent_id, head])?;
        if inserted != 0 {
            tx.execute(
                "UPDATE merge_intents SET reason = 'updating_branch', detail = ?2 WHERE id = ?1",
                params![intent_id, detail],
            )?;
        }
        tx.commit()?;
        Ok(inserted != 0)
    }

    /// Only a confirmed GitHub-generated merge of the approved head advances
    /// approval. Authored pushes never enter this path.
    pub fn finish_merge_branch_update(&self, intent_id: &str, before: &str, after: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE merge_branch_updates SET result_head = ?3 WHERE intent_id = ?1 AND head_sha = ?2",
            params![intent_id, before, after],
        )?;
        let changed = tx.execute(
            "UPDATE merge_intents SET approved_head_sha = ?3, reason = 'branch_update_ci',
                detail = 'The branch was updated. Waiting for CI on the updated head before merging.'
             WHERE id = ?1 AND status = 'active' AND (approved_head_sha = ?2 OR decided_head_sha = ?2)
                AND reason = 'updating_branch'",
            params![intent_id, before, after],
        )?;
        tx.commit()?;
        Ok(changed != 0)
    }

    /// An abandoned reservation is surfaced after five minutes, including on restart.
    pub fn merge_branch_update_expired(&self, intent_id: &str) -> Result<bool> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT started_at <= unixepoch() - 300 FROM merge_branch_updates
             WHERE intent_id = ?1 AND result_head IS NULL ORDER BY started_at DESC LIMIT 1",
                [intent_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }
}
