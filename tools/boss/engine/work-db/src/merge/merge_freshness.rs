//! Record of bringing a PR with an old base up to date before submitting it to
//! the merge queue.
//!
//! One row per merge request (`merge_intent_id` is unique), which is what
//! bounds the update to once per request however fast the base branch moves.
//! The rows also keep the old base, new base and result of every update so the
//! cost of the updates can be compared with the queue ejections they prevent.

use boss_protocol::MergeIntent;

use crate::*;

pub(crate) const MIGRATION_ID: &str = "20261223_2100_merge_freshness_updates";

/// Card detail prefix while the engine is rebasing the PR.
pub const MERGE_FRESHNESS_UPDATING_PREFIX: &str = "Updating to the latest ";
/// Card detail prefix once the rebase is pushed and checks are pending.
pub const MERGE_FRESHNESS_UPDATED_PREFIX: &str = "Updated to the latest ";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_freshness_updates (
            merge_intent_id       TEXT PRIMARY KEY,
            work_item_id          TEXT NOT NULL,
            pr_url                TEXT NOT NULL,
            base_branch           TEXT NOT NULL,
            old_head_sha          TEXT NOT NULL,
            old_base_sha          TEXT NOT NULL,
            old_base_committed_at INTEGER NOT NULL,
            behind_by             INTEGER NOT NULL,
            new_head_sha          TEXT,
            new_base_sha          TEXT,
            result                TEXT NOT NULL,
            created_at            TEXT NOT NULL,
            finished_at           TEXT
         );
         CREATE INDEX IF NOT EXISTS merge_freshness_updates_pr
             ON merge_freshness_updates (work_item_id, pr_url);",
    )?;
    Ok(())
}

/// How an update ended. [`Self::Updating`] is the only non-terminal value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeFreshnessResult {
    Updating,
    /// Rebased and pushed; required checks run again on the new head.
    Updated,
    /// The rebase conflicted and went to automatic conflict resolution.
    Conflict,
    /// Rebased and pushed, but the new head deletes merged work and is held
    /// until a person signs that off.
    HaltedForSignoff,
    /// The rebase did not happen; the head is unchanged.
    Failed,
    /// The engine restarted while the rebase was running.
    Interrupted,
}

impl MergeFreshnessResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Updating => "updating",
            Self::Updated => "updated",
            Self::Conflict => "conflict",
            Self::HaltedForSignoff => "halted_for_signoff",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "updating" => Self::Updating,
            "updated" => Self::Updated,
            "conflict" => Self::Conflict,
            "halted_for_signoff" => Self::HaltedForSignoff,
            "failed" => Self::Failed,
            _ => Self::Interrupted,
        }
    }
}

/// What is known when an update starts.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MergeFreshnessStart {
    pub merge_intent_id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub base_branch: String,
    pub old_head_sha: String,
    pub old_base_sha: String,
    /// Commit time of `old_base_sha`, in epoch seconds.
    pub old_base_committed_at: i64,
    pub behind_by: i64,
    /// Card text shown while the update runs.
    pub card_detail: String,
}

/// A recorded update.
#[derive(bon::Builder)]
#[builder(on(String, into))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeFreshnessUpdate {
    pub merge_intent_id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub base_branch: String,
    pub old_head_sha: String,
    pub old_base_sha: String,
    pub old_base_committed_at: i64,
    pub behind_by: i64,
    pub new_head_sha: Option<String>,
    pub new_base_sha: Option<String>,
    pub result: MergeFreshnessResult,
    pub created_at: String,
    pub finished_at: Option<String>,
}

/// The end of an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeFreshnessFinish {
    pub result: MergeFreshnessResult,
    pub new_head_sha: Option<String>,
    pub new_base_sha: Option<String>,
    /// Card text for a request that keeps waiting on the update's outcome.
    /// `None` restores the ordinary waiting text.
    pub card_detail: Option<String>,
}

sql_table_mapper! {
    const SELECT_MERGE_FRESHNESS_UPDATE from "merge_freshness_updates";
    fn map_update -> MergeFreshnessUpdate {
        merge_intent_id, work_item_id, pr_url, base_branch, old_head_sha, old_base_sha, old_base_committed_at,
        behind_by, new_head_sha, new_base_sha, result: (result_column), created_at, finished_at,
    }
}

fn result_column(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<MergeFreshnessResult> {
    Ok(MergeFreshnessResult::parse(&row.get::<_, String>(index)?))
}

/// Restore the ordinary waiting text on a request still showing update text.
fn restore_card(conn: &Connection, work_item_id: &str, pr_url: &str, card_detail: Option<&str>) -> Result<()> {
    conn.execute(
        "UPDATE merge_intents SET detail = COALESCE(?3, CASE WHEN reason = 'waiting_for_checks'
                THEN 'Will merge when checks pass' ELSE 'Merge requested: waiting for automatic repairs' END)
          WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active' AND detail LIKE ?4 || '%'",
        params![work_item_id, pr_url, card_detail, MERGE_FRESHNESS_UPDATING_PREFIX],
    )?;
    Ok(())
}

/// Whether an update is rebasing exactly the head this request approved. A
/// second Merge click during an update makes a newer request whose push must
/// not read as an outside change.
pub(crate) fn update_in_flight_on(conn: &Connection, intent: &MergeIntent) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM merge_freshness_updates
          WHERE work_item_id = ?1 AND pr_url = ?2 AND result = 'updating' AND old_head_sha = ?3)",
        params![intent.work_item_id, intent.pr_url, intent.approved_head_sha],
        |row| row.get(0),
    )?)
}

/// Whether a finished base update turned the head `intent` approved into
/// `head`, with no queue dequeue since. A request made while the update ran
/// approved the old head, and the change under it is the engine's own.
pub(crate) fn update_produced_head_in(conn: &Connection, intent: &MergeIntent, head: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM merge_freshness_updates u
          WHERE u.work_item_id = ?1 AND u.pr_url = ?2 AND u.result = 'updated'
            AND u.old_head_sha = ?3 AND u.new_head_sha = ?4
            AND NOT EXISTS (SELECT 1 FROM merge_intents mi WHERE mi.id = ?5
              AND mi.last_dequeue_at IS NOT NULL
              AND (u.finished_at IS NULL OR CAST(u.finished_at AS INTEGER) < mi.last_dequeue_at)))",
        params![
            intent.work_item_id,
            intent.pr_url,
            intent.approved_head_sha,
            head,
            intent.id
        ],
        |row| row.get(0),
    )?)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// The update recorded for one merge request.
    pub fn merge_freshness_update(&self, merge_intent_id: &str) -> Result<Option<MergeFreshnessUpdate>> {
        self.query_opt(
            &format!("{SELECT_MERGE_FRESHNESS_UPDATE} WHERE merge_intent_id = ?1"),
            [merge_intent_id],
            map_update,
        )
    }

    /// The head being rebased when any request's update of this PR is still
    /// running.
    pub fn running_merge_freshness_update_head(&self, work_item_id: &str, pr_url: &str) -> Result<Option<String>> {
        self.query_opt(
            "SELECT old_head_sha FROM merge_freshness_updates
                  WHERE work_item_id = ?1 AND pr_url = ?2 AND result = 'updating'",
            params![work_item_id, pr_url],
            |row| row.get(0),
        )
    }

    /// Whether `head_sha` is a merge-queue repair the engine accepted and sent
    /// back to the queue. Updating its base would cost the PR another CI round.
    pub fn is_accepted_queue_repair_head(&self, work_item_id: &str, pr_url: &str, head_sha: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM ci_remediations
                  WHERE work_item_id = ?1 AND pr_url = ?2 AND head_sha_after = ?3
                    AND failure_reason = 'verified_requeue')",
            params![work_item_id, pr_url, head_sha],
            |row| row.get(0),
        )?)
    }

    /// Whether the active request on this PR was made by a person, not by an
    /// engine automation. `None` when there is no active request.
    pub fn active_merge_intent_is_requested_by_person(&self, work_item_id: &str, pr_url: &str) -> Result<Option<bool>> {
        self.query_opt(
            "SELECT origin != ?3 FROM merge_intents
                  WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
            params![work_item_id, pr_url, MERGE_INTENT_ORIGIN_AUTOMATIC],
            |row| row.get(0),
        )
    }

    /// Put `detail` on the card of the active request for this PR.
    pub fn set_merge_freshness_card(&self, work_item_id: &str, pr_url: &str, detail: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE merge_intents SET detail = ?3 WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
            params![work_item_id, pr_url, detail],
        )?;
        Ok(())
    }

    /// Claim the one update this merge request is allowed and show it on the
    /// card. `false` when the request already used it or is no longer active.
    pub fn begin_merge_freshness_update(&self, start: &MergeFreshnessStart) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "INSERT OR IGNORE INTO merge_freshness_updates
                (merge_intent_id, work_item_id, pr_url, base_branch, old_head_sha, old_base_sha,
                 old_base_committed_at, behind_by, result, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
              WHERE EXISTS(SELECT 1 FROM merge_intents WHERE id = ?1 AND status = 'active')",
            params![
                start.merge_intent_id,
                start.work_item_id,
                start.pr_url,
                start.base_branch,
                start.old_head_sha,
                start.old_base_sha,
                start.old_base_committed_at,
                start.behind_by,
                MergeFreshnessResult::Updating.as_str(),
                now_string(),
            ],
        )?;
        if changed > 0 {
            tx.execute(
                "UPDATE merge_intents SET detail = ?2 WHERE id = ?1",
                params![start.merge_intent_id, start.card_detail],
            )?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Record how a running update ended and replace its card text.
    pub fn finish_merge_freshness_update(&self, merge_intent_id: &str, finish: &MergeFreshnessFinish) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some((work_item_id, pr_url)): Option<(String, String)> = tx
            .query_row(
                "UPDATE merge_freshness_updates
                    SET result = ?2, new_head_sha = ?3, new_base_sha = ?4, finished_at = ?5
                  WHERE merge_intent_id = ?1 AND result = 'updating'
                  RETURNING work_item_id, pr_url",
                params![
                    merge_intent_id,
                    finish.result.as_str(),
                    finish.new_head_sha,
                    finish.new_base_sha,
                    now_string(),
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
        else {
            return Ok(false);
        };
        restore_card(&tx, &work_item_id, &pr_url, finish.card_detail.as_deref())?;
        tx.commit()?;
        Ok(true)
    }

    /// Close updates that a previous engine process left running, so their
    /// merge requests submit instead of waiting forever. Call once at startup.
    pub fn reconcile_stale_merge_freshness_updates(&self) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stale: Vec<(String, String)> = {
            let mut stmt =
                tx.prepare("SELECT work_item_id, pr_url FROM merge_freshness_updates WHERE result = 'updating'")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let closed = tx.execute(
            "UPDATE merge_freshness_updates SET result = ?1, finished_at = ?2 WHERE result = 'updating'",
            params![MergeFreshnessResult::Interrupted.as_str(), now_string()],
        )?;
        for (work_item_id, pr_url) in stale {
            restore_card(&tx, &work_item_id, &pr_url, None)?;
        }
        tx.commit()?;
        Ok(closed)
    }
}
