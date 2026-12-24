//! A review fix holding a merge request also takes the PR out of Trunk's queue.
//!
//! The hold stamps the active Trunk submission
//! [`TRUNK_INTENT_HELD_FOR_REVIEW`] in its own transaction. The queue poller
//! cancels it, retries failures, records a merge that wins the race, and then
//! parks the submission as [`TRUNK_INTENT_HELD_CANCELLED`] until the settle
//! step releases the hold and asks for it to be submitted again.

use crate::trunk_merge_intents::{TRUNK_INTENT_HELD_CANCELLED, TRUNK_INTENT_HELD_FOR_REVIEW, TRUNK_INTENT_WITHDRAW};
use crate::*;

const METADATA_KEY: &str = "review_fix_hold_withdraws_trunk_submission";

/// The kill switch as SQL. Mirrors [`METADATA_KEY`]; on unless explicitly
/// turned off.
const ENABLED_SQL: &str =
    "COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'review_fix_hold_withdraws_trunk_submission'), 1)";

/// Stamp the active Trunk submission of `pr_url` as owing a cancel for a
/// review-fix hold. Returns whether it did. A submission that is already held,
/// or whose request ended, is left as it is.
pub(crate) fn hold_trunk_submission_in_tx(conn: &Connection, work_item_id: &str, pr_url: &str) -> Result<bool> {
    let changed = conn.execute(
        &format!(
            "UPDATE trunk_merge_intents
             SET last_trunk_state = ?3, last_trunk_state_at = ?4
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'
               AND (last_trunk_state IS NULL OR last_trunk_state NOT IN (?3, ?5, ?6))
               AND {ENABLED_SQL}"
        ),
        params![
            work_item_id,
            pr_url,
            TRUNK_INTENT_HELD_FOR_REVIEW,
            now_string(),
            TRUNK_INTENT_HELD_CANCELLED,
            TRUNK_INTENT_WITHDRAW,
        ],
    )?;
    Ok(changed > 0)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the runtime flag at boot and whenever its override changes.
    pub fn set_review_fix_hold_withdraws_trunk_submission(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![METADATA_KEY, if enabled { "true" } else { "false" }],
        )?;
        Ok(())
    }

    /// Whether a review-fix hold withdraws the Trunk submission.
    pub fn review_fix_hold_withdraws_trunk_submission(&self) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.query_row(&format!("SELECT {ENABLED_SQL}"), [], |row| row.get(0))?)
    }

    /// A submission reached Trunk after a hold was stamped on its intent.
    /// Any cancel already confirmed ran before the entry existed, so owe it
    /// again. Returns whether the intent is held.
    pub fn reowe_trunk_merge_intent_hold_cancel(&self, intent_id: &str) -> Result<bool> {
        let changed = self.connect()?.execute(
            "UPDATE trunk_merge_intents SET last_trunk_state = ?2
             WHERE id = ?1 AND status = 'active' AND last_trunk_state IN (?2, ?3)",
            params![intent_id, TRUNK_INTENT_HELD_FOR_REVIEW, TRUNK_INTENT_HELD_CANCELLED],
        )?;
        Ok(changed > 0)
    }

    /// Give up on a cancel that was owed but not yet confirmed, so the
    /// submission is tracked again. Used when the flag is turned off.
    pub fn forget_trunk_merge_intent_hold(&self, id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE trunk_merge_intents
             SET last_trunk_state = NULL, last_trunk_state_at = NULL
             WHERE id = ?1 AND status = 'active' AND last_trunk_state = ?2",
            params![id, TRUNK_INTENT_HELD_FOR_REVIEW],
        )?;
        Ok(changed > 0)
    }
}

#[cfg(test)]
#[path = "review_hold_withdrawal_tests.rs"]
mod tests;
