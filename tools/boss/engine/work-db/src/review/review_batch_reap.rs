//! Reaping and ended-PR retirement of non-terminal review batches.

use anyhow::Result;
use boss_activity_ledger::ReviewFailure;
use boss_protocol::{CreateAttentionItemInput, ReviewBatchPhase};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use super::review_batches::{
    MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS, PR_REVIEW_BATCH_STALE_ATTENTION_KIND,
    release_held_revision_after_terminal_batch_in_tx,
};
use crate::{PendingEvents, WorkDb, commit_and_publish, now_string, stage_execution_terminal};

#[work_db_boundary::instrument]
impl WorkDb {
    /// Fail non-terminal review batches that can never settle, so they stop
    /// occupying global reservation units.
    ///
    /// A batch is reaped when its cycle root is deleted, or when its cycle
    /// root is already terminal (`done`/`archived`) **and the batch is not a
    /// `post_merge` batch** — a post-merge batch's root is `done` by
    /// construction (the merge poller creates the batch in the same pass
    /// that marks the root merged), so that disjunct would reap every
    /// post-merge batch on the sweep pass immediately after it spawns. Also
    /// reaped: any batch (post-merge included) that has been
    /// `collecting`/`supervising`/`applying` past `stale_secs` with no
    /// non-terminal member execution and no retryable dead leaf (the
    /// leaf-retry sweep still owns those). Each reaped batch is marked
    /// `failed` and gets a [`PR_REVIEW_BATCH_STALE_ATTENTION_KIND`] item.
    pub fn reap_inert_review_batches(&self, stale_secs: u64) -> Result<Vec<String>> {
        let cutoff = (boss_engine_utils::epoch_time::now_epoch_secs() as u64)
            .saturating_sub(stale_secs)
            .to_string();
        let unproductive_completed = crate::review_verdicts::unproductive_completed_pr_review_sql();
        let sql = format!(
            "SELECT b.id, b.cycle_root_id, b.pr_url, t.deleted_at
             FROM pr_review_batches b
             JOIN tasks t ON t.id = b.cycle_root_id
             WHERE b.status NOT IN ('completed', 'failed')
               AND (
                 t.deleted_at IS NOT NULL
                 OR (b.phase != 'post_merge' AND t.status IN ('done', 'archived'))
                 OR (
                   b.quota_parked_reason IS NULL
                   AND CAST(b.updated_at AS INTEGER) < CAST(?1 AS INTEGER)
                   AND NOT EXISTS (
                     SELECT 1
                     FROM pr_review_batch_members m
                     JOIN work_executions we ON we.id = m.execution_id
                     WHERE m.batch_id = b.id
                       AND we.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')
                   )
                   AND NOT EXISTS (
                     SELECT 1
                     FROM pr_review_batch_members member
                     JOIN work_executions we ON we.id = member.execution_id
                     WHERE member.batch_id = b.id
                       AND member.role IN ('agy_reviewer', 'claude_reviewer', 'codex_reviewer', 'grok_reviewer')
                       AND member.status IN ('pending', 'running', 'failed')
                       AND member.attempt < 2
                       AND NOT EXISTS (
                         SELECT 1 FROM pr_review_batch_members retry
                         WHERE retry.batch_id = member.batch_id
                           AND (b.single_reviewer != 0 OR retry.role = member.role)
                           AND retry.attempt = member.attempt + 1
                       )
                       AND (we.status IN ('orphaned', 'abandoned', 'failed', 'cancelled')
                            OR {unproductive_completed})
                   )
                 )
               )
             ORDER BY b.updated_at ASC, b.id ASC"
        );
        let mut conn = self.connect()?;
        let rows: Vec<(String, String, String, Option<String>)> = {
            let mut statement = conn.prepare(&sql)?;
            let mapped = statement.query_map(params![cutoff], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };
        self.fail_review_batch_rows(&mut conn, rows, stale_secs, false, None)
    }

    /// Fail the live pre-merge review batches of a chain whose PR just merged
    /// or closed. The PR ending is the reason, so unlike
    /// [`Self::reap_inert_review_batches`] this files no
    /// [`PR_REVIEW_BATCH_STALE_ATTENTION_KIND`] item (nothing is wrong that a
    /// human has to decide) and records the abandon cause
    /// `review_batch_pr_ended` on the member executions it retires. Only the
    /// batches reviewing `pr_url` are failed, so a replacement PR under the
    /// same root keeps its own review. Post-merge batches are left alone.
    /// `ended_reason` is stamped on retired member executions and open runs
    /// when given (for example `"parent PR merged"`). Returns the failed
    /// batch ids.
    pub fn fail_pre_merge_review_batches_for_ended_pr(
        &self,
        chain_root_id: &str,
        pr_url: &str,
        ended_reason: Option<&str>,
    ) -> Result<Vec<String>> {
        let mut conn = self.connect()?;
        let root = crate::chain_helpers::chain_root(&conn, chain_root_id)?;
        let rows: Vec<(String, String, String, Option<String>)> = {
            let mut statement = conn.prepare(
                "SELECT b.id, b.cycle_root_id, b.pr_url, t.deleted_at
                 FROM pr_review_batches b
                 JOIN tasks t ON t.id = b.cycle_root_id
                 WHERE b.cycle_root_id = ?1
                   AND b.phase = 'pre_merge'
                   AND b.status NOT IN ('completed', 'failed')
                 ORDER BY b.updated_at ASC, b.id ASC",
            )?;
            let mapped = statement.query_map(params![root], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?;
            mapped
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter(|(_, _, batch_pr_url, _)| crate::merge_evidence::same_binding(batch_pr_url, pr_url))
                .collect()
        };
        self.fail_review_batch_rows(&mut conn, rows, 0, true, ended_reason)
    }

    /// Fail each listed batch, retire its non-terminal members and release
    /// the revisions held for its head. `pr_ended` marks a batch retired
    /// because its PR merged or closed: it takes the `review_batch_pr_ended`
    /// abandon cause and files no stale-batch attention.
    fn fail_review_batch_rows(
        &self,
        conn: &mut rusqlite::Connection,
        rows: Vec<(String, String, String, Option<String>)>,
        stale_secs: u64,
        pr_ended: bool,
        ended_reason: Option<&str>,
    ) -> Result<Vec<String>> {
        let now = now_string();
        let mut reaped = Vec::new();
        for (batch_id, cycle_root_id, pr_url, deleted_at) in rows {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut pending = PendingEvents::new();
            // Read before the write below so the release that follows knows
            // which head this batch was the review of.
            let reaped_target: Option<(String, String)> = tx
                .query_row(
                    "SELECT phase, target_sha FROM pr_review_batches WHERE id = ?1",
                    params![batch_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let failure = if pr_ended {
                ReviewFailure::Moot
            } else {
                ReviewFailure::Genuine
            };
            boss_activity_ledger::record_review_failed(&tx, &batch_id, failure)?;
            let changed = tx.execute(
                "UPDATE pr_review_batches
                 SET status = 'failed', completed_at = ?2, updated_at = ?2,
                     quota_parked_reason = NULL, quota_parked_until = NULL
                 WHERE id = ?1 AND status NOT IN ('completed', 'failed')",
                params![batch_id, now],
            )?;
            if changed == 0 {
                tx.commit()?;
                continue;
            }
            // Reaping is a terminal decision for the batch's head like any
            // other failure, so it releases the revisions held for that head
            // as `fail_review_batch_with_attention` does. Nothing else
            // releases a revision held for a reaped batch's head until a
            // replacement generation decides that head, and nothing does once
            // the generation cap allows no replacement.
            let pre_merge_reaped_target = reaped_target.as_ref().and_then(|(phase, target_sha)| {
                (phase == ReviewBatchPhase::PreMerge.as_str() && deleted_at.is_none()).then_some(target_sha.as_str())
            });
            if let Some(target_sha) = pre_merge_reaped_target {
                for released_id in
                    release_held_revision_after_terminal_batch_in_tx(&tx, &cycle_root_id, target_sha, &now)?
                {
                    crate::cascade_dependents_after_prereq_status_change(
                        &mut pending,
                        &tx,
                        &released_id,
                        "in_review",
                        &now,
                    )?;
                }
            }
            // The dead-root branch (`deleted_at IS NOT NULL`, or `status IN
            // (done, archived)` for a non-post-merge batch) bypasses the
            // staleness branch's "no non-terminal member" guard, so a batch
            // reaped this way can still have leaf reviewers actually
            // running in review-pool slots. Terminalize them in the same
            // transaction that frees the batch's reservation, so the
            // physical slots are freed at the same moment — otherwise
            // admission would let another batch in while up to
            // `PRE_MERGE_BATCH_RESERVATION_UNITS` physical slots are still
            // occupied, and the orphaned leaves would later settle silently
            // against a batch that is already `failed`.
            //
            // Collect the ids the UPDATE below is about to terminalize
            // FIRST, then stage an `ExecutionTerminal` event per row — the
            // same pattern `abandon_stranded_executions_on_closed_work_items`
            // uses. A raw UPDATE alone would leave a still-`running`
            // reviewer with no terminal event — nothing tears down its
            // pane, cube lease, or worker process even though the DB now
            // says `abandoned`.
            let member_execution_ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT we.id
                     FROM work_executions we
                     JOIN pr_review_batch_members m ON m.execution_id = we.id
                     WHERE m.batch_id = ?1
                       AND we.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')",
                )?;
                stmt.query_map(params![batch_id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let ended_summary = ended_reason.unwrap_or("PR merged or closed before review completed");
            if pr_ended {
                crate::task_status_audit::abandon(
                    &tx,
                    crate::task_status_audit::abandon_cause::REVIEW_BATCH_PR_ENDED,
                    "UPDATE work_executions
                     SET status = 'abandoned',
                         finished_at = ?2,
                         last_error = COALESCE(last_error, ?3)
                     WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)
                       AND status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')",
                    params![batch_id, now, ended_summary],
                )?;
            } else {
                crate::task_status_audit::abandon(
                    &tx,
                    crate::task_status_audit::abandon_cause::REVIEW_BATCH_REAPED,
                    "UPDATE work_executions
                     SET status = 'abandoned', finished_at = ?2
                     WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)
                       AND status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')",
                    params![batch_id, now],
                )?;
            }
            tx.execute(
                "UPDATE work_runs
                 SET status = 'cancelled',
                     finished_at = COALESCE(finished_at, ?2),
                     result_summary = COALESCE(result_summary, ?3)
                 WHERE execution_id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)
                   AND (status = 'active' OR finished_at IS NULL)",
                params![
                    batch_id,
                    now,
                    if pr_ended { ended_summary } else { "Review batch reaped" }
                ],
            )?;
            for execution_id in &member_execution_ids {
                stage_execution_terminal(&mut pending, &tx, execution_id, &cycle_root_id)?;
            }
            tx.execute(
                "UPDATE pr_review_batch_members
                 SET status = 'failed', terminal_at = ?2, updated_at = ?2
                 WHERE batch_id = ?1 AND status IN ('pending', 'running')",
                params![batch_id, now],
            )?;
            if deleted_at.is_none() && !pr_ended {
                crate::workitems::insert_attention_item_row(
                    &tx,
                    &CreateAttentionItemInput::builder()
                        .work_item_id(&cycle_root_id)
                        .kind(PR_REVIEW_BATCH_STALE_ATTENTION_KIND)
                        .title("Automated reviewer: review batch reaped")
                        .body_markdown(format!(
                            "The review batch `{batch_id}` for {pr_url} was marked failed because its \
                             cycle root is gone or its members have not moved within {stale_secs}s \
                             with nothing left to retry. Its reservation is released so other PRs can \
                             be reviewed. If the PR is still open and no reviewer reported for this \
                             head, the deferred-admission sweep re-admits one replacement batch for \
                             the current head on its own (generation cap \
                             {MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS}); a second reap leaves the \
                             head unreviewed for a human to decide."
                        ))
                        .build(),
                )?;
            }
            if !pr_ended && let Some(target_sha) = pre_merge_reaped_target {
                let _ = crate::merge_intent::stage_wait_satisfied_if_active_in_tx(
                    &tx,
                    &mut pending,
                    &cycle_root_id,
                    "review_ended_without_verdict",
                    Some(target_sha),
                )?;
            }
            commit_and_publish(tx, pending, &self.event_bus)?;
            reaped.push(batch_id);
        }
        Ok(reaped)
    }
}
