//! Ending a merge request also calls off what was submitted for it.
//!
//! Most endings are made by triggers on `tasks`, which change only
//! `merge_intents`. Without this, the GitHub merge queue entry, the armed
//! auto-merge or the Trunk submission stays live and the old head can still
//! merge. The trigger here marks those submissions in the same transaction;
//! the existing disarm drain and Trunk queue poller then withdraw them, retry
//! failures, and record a merge that wins the race.

use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261223_1500_merge_request_end_withdraws_submission";

const METADATA_KEY: &str = "merge_request_end_withdraws_submission";

/// The kill switch as SQL, for triggers and listings. Mirrors [`METADATA_KEY`];
/// on unless explicitly turned off.
pub(crate) const ENABLED_SQL: &str =
    "COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'merge_request_end_withdraws_submission'), 1)";

/// Endings that leave the submission alone: a newer request supersedes the
/// old one and still wants the merge, `merged` has nothing left to withdraw,
/// and a confirmed merge of this PR (`pr_merge_evidence`) leaves nothing to
/// withdraw either. A card's status says nothing about the PR: a card dragged
/// to Done still has a live submission. Automatic-origin requests have their
/// own lifecycle trigger.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    if !table_exists(conn, "merge_intents")? || !table_exists(conn, "tasks")? {
        return Ok(());
    }
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS merge_intents_withdraw_submission_on_end;
         CREATE TRIGGER merge_intents_withdraw_submission_on_end
         AFTER UPDATE OF status ON merge_intents
         WHEN OLD.status = 'active'
          AND NEW.status NOT IN ('active', 'superseded', 'merged')
          AND NEW.origin IS NOT 'automatic'
          AND {ENABLED_SQL}
          AND NOT EXISTS (SELECT 1 FROM pr_merge_evidence
                           WHERE root_task_id = NEW.work_item_id
                             AND (lower(NEW.pr_url) = canonical_pr_url
                                  OR lower(NEW.pr_url) GLOB canonical_pr_url || '[/?#]*'))
         BEGIN
             -- Drop the card's queue presentation while the submissions are
             -- still marked live. The sweep re-reads GitHub, so a PR that is
             -- still queued shows as queued until the dequeue lands.
             UPDATE tasks
             SET merge_queue_state = NULL,
                 merge_queue_detail = CASE
                     WHEN json_valid(merge_queue_detail)
                          AND json_extract(merge_queue_detail, '$.disarm_error') IS NOT NULL
                     THEN json_object('disarm_error', json_extract(merge_queue_detail, '$.disarm_error'))
                     ELSE NULL
                 END
             WHERE id = NEW.work_item_id AND pr_url = NEW.pr_url
               AND merge_queue_state IS NOT 'resolving_conflicts'
               AND (EXISTS (SELECT 1 FROM github_merge_intents
                             WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url AND status = 'active')
                 OR EXISTS (SELECT 1 FROM trunk_merge_intents
                             WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url AND status = 'active'));
             DELETE FROM merge_confirmed_revisions
             WHERE work_item_id = NEW.work_item_id
               AND intent_id IN (SELECT id FROM github_merge_intents
                                  WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url AND status = 'active');
             UPDATE github_merge_intents SET status = 'disarm_pending'
             WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url AND status = 'active';
             UPDATE trunk_merge_intents
             SET last_trunk_state = '{TRUNK_INTENT_WITHDRAW}',
                 last_trunk_state_at = CAST(CAST(strftime('%s', 'now') AS INTEGER) AS TEXT)
             WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url AND status = 'active'
               AND last_trunk_state IS NOT '{TRUNK_INTENT_WITHDRAW}';
         END;"
    ))?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the runtime flag at boot and whenever its override changes.
    pub fn set_merge_request_end_withdraws_submission(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![METADATA_KEY, if enabled { "true" } else { "false" }],
        )?;
        Ok(())
    }

    /// Whether ending a merge request withdraws its submission.
    pub fn merge_request_end_withdraws_submission(&self) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.query_row(&format!("SELECT {ENABLED_SQL}"), [], |row| row.get(0))?)
    }
}

#[cfg(test)]
#[path = "merge_end_withdrawal_tests.rs"]
mod tests;
