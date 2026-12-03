//! Continue a merge request without manufacturing another owner approval.

use super::*;
use boss_protocol::MergeIntent;

/// End the owner request in the same transaction as a definitive repair stop.
pub(crate) fn pause_for_owner(conn: &Connection, id: &str, detail: &str) -> Result<()> {
    let intent: Option<String> = conn
        .query_row(
            "SELECT id FROM merge_intents WHERE work_item_id = ?1 AND status = 'active'",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(intent) = intent {
        crate::merge_intent::end_by_id(
            conn,
            &intent,
            &MergeIntentEnd {
                status: boss_protocol::MERGE_INTENT_NEEDS_REVIEW,
                reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
                detail: Some(detail.to_owned()),
                decided_head_sha: None,
            },
        )?;
    }
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Hand a completed mechanical repair back to its original merge request
    /// while checks settle, instead of recording a new approval of its head.
    pub fn hold_merge_intent_after_conflict(&self, intent: &MergeIntent) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if crate::merge_intent::query_active(&tx, &intent.work_item_id, &intent.pr_url)?
            .is_none_or(|active| active.id != intent.id)
        {
            return Ok(false);
        }
        let changed = crate::merge_conflict_merging::stop(&tx, &intent.work_item_id, "Waiting for required checks")?;
        crate::merge_conflict_merging::clear_stopped(&tx, &intent.work_item_id)?;
        tx.commit()?;
        Ok(changed)
    }

    /// Transfer a local check wait to the existing repair producers without
    /// replacing its id, original head or request time.
    pub fn hold_merge_intent_for_repair(&self, intent_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.execute(
            "UPDATE merge_intents SET reason = NULL,
                 detail = 'Merge requested: waiting for automatic repairs'
             WHERE id = ?1 AND status = 'active' AND reason = 'waiting_for_checks'",
            [intent_id],
        )? > 0)
    }

    /// Legacy conflict continuations must also honor a withdrawn owner request.
    pub fn merge_intent_ended(&self, id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM merge_intents WHERE work_item_id = ?1 AND pr_url = ?2)
             AND NOT EXISTS(SELECT 1 FROM merge_intents WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active')",
            params![id, pr_url],
            |row| row.get(0),
        )?)
    }

    /// A repair must name the current commit, not merely have run sometime
    /// since approval. The execution receipt covers the race where the poller
    /// retired an attempt before its revision recorded the produced commit.
    pub fn merge_intent_repaired_head(&self, intent: &MergeIntent, head: &str) -> Result<bool> {
        let conn = self.connect()?;
        let mut repaired = false;
        for table in ["conflict_resolutions", "ci_remediations"] {
            repaired |= conn.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {table} a
                     WHERE a.work_item_id = ?1 AND a.pr_url = ?2
                       AND CAST(a.created_at AS INTEGER) >= CAST(?3 AS INTEGER)
                       AND a.status NOT IN ('pending', 'running', 'deferred', 'predicted', 'failed')
                       AND NOT EXISTS (SELECT 1 FROM merge_intents mi WHERE mi.id = ?6
                           AND mi.last_dequeue_at IS NOT NULL
                           AND (a.finished_at IS NULL OR CAST(a.finished_at AS INTEGER) < mi.last_dequeue_at))
                       AND ((a.status = 'succeeded' AND ?4 = ?5)
                           OR NULLIF(a.head_sha_after, '') = ?4 OR EXISTS (
                           SELECT 1 FROM work_executions e
                           WHERE e.work_item_id = a.revision_task_id
                             AND e.status = 'completed' AND e.pr_head_after = ?4)))"
                ),
                params![
                    intent.work_item_id,
                    intent.pr_url,
                    intent.requested_at,
                    head,
                    intent.approved_head_sha,
                    intent.id
                ],
                |row| row.get::<_, bool>(0),
            )?;
        }
        Ok(repaired)
    }

    /// Remember a semantic decision for this exact repaired head. A check wait
    /// or restart does not need another model call; every new head is compared
    /// against the original approval again, so small changes cannot accumulate.
    pub fn record_merge_intent_review(&self, intent_id: &str, head: &str, detail: &str) -> Result<bool> {
        Ok(self.connect()?.execute(
            "UPDATE merge_intents SET decided_head_sha = ?2, detail = ?3
             WHERE id = ?1 AND status = 'active'",
            params![intent_id, head, format!("Merge requested: {detail}")],
        )? > 0)
    }

    /// Commit a continuation only if the same owner request still stands.
    /// Cancellation during the GitHub call must not resurrect the request.
    pub fn record_merge_intent_continuation(&self, intent: &MergeIntent, head: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if crate::merge_intent::query_active(&tx, &intent.work_item_id, &intent.pr_url)?
            .is_none_or(|active| active.id != intent.id)
        {
            return Ok(false);
        }
        let outcome = crate::github_merge_intents::record_github_merge_intent_in_tx(
            &tx,
            &GithubMergeIntentInsertInput::builder()
                .work_item_id(&intent.work_item_id)
                .pr_url(&intent.pr_url)
                .head_sha(head)
                .build(),
            &boss_engine_storage_values::merge_queue_section::queued_no_position_detail(),
        )?;
        tx.execute(
            "UPDATE merge_intents SET automatic_merges = automatic_merges + ?2,
                 decided_head_sha = ?3, reason = NULL, detail = NULL, fix_owed_since = NULL
             WHERE id = ?1 AND status = 'active'",
            params![intent.id, i64::from(outcome.inserted), head],
        )?;
        tx.commit()?;
        Ok(true)
    }
}
