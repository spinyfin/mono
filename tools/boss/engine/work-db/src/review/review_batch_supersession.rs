//! Retire frozen review targets at dispatch and at existing PR-head observations.
use anyhow::{Context, Result, ensure};
use boss_protocol::{ReviewBatchPhase, ReviewBatchStatus};
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::{PendingEvents, WorkDb, commit_and_publish, now_string, stage_execution_terminal};

const FLAG: &str = "review_batch_head_freshness";

#[work_db_boundary::instrument]
impl WorkDb {
    /// Final dispatch check, including quota readmission. Unknown heads fail
    /// closed; no new timer or GitHub polling loop is introduced.
    pub async fn check_review_batch_head_before_start(&self, execution_id: &str) -> Result<()> {
        if self.get_metadata(FLAG)?.as_deref() == Some("false") {
            return Ok(());
        }
        let Some(member) = self.review_batch_member_for_execution(execution_id)? else {
            return Ok(());
        };
        let batch = self.review_batch(&member.batch_id)?.context("review batch missing")?;
        if batch.phase != ReviewBatchPhase::PreMerge {
            return Ok(());
        }
        ensure!(
            !matches!(batch.status, ReviewBatchStatus::Completed | ReviewBatchStatus::Failed),
            "review batch is already terminal"
        );
        let generation = self.pr_head_observation_generation(&batch.cycle_root_id)?;
        let observation = crate::pr_state::bounded_inspect(
            self.pr_state_checker.clone(),
            &batch.pr_url,
            crate::pr_state::PR_QUERY_TIMEOUT,
        )
        .await?;
        ensure!(
            observation.open_state == crate::PrOpenState::Open,
            "review PR is no longer open"
        );
        let head = observation
            .head_sha
            .filter(|sha| !sha.is_empty())
            .context("review PR head is unknown")?;
        self.supersede_review_batches_for_head_inner(
            &batch.cycle_root_id,
            &batch.pr_url,
            &head,
            Some((&batch.id, generation)),
        )?;
        ensure!(head == batch.target_sha, "review batch superseded by PR head {head}");
        // An event may have retired this member while the network read ran.
        ensure!(
            !self.get_execution(execution_id)?.status.is_terminal(),
            "review member was retired"
        );
        Ok(())
    }

    /// Cancel stale members, including running ones, and queue durable admission
    /// of the current head. Terminal events tear down workers through the normal
    /// lifecycle. Late reports cannot advance the failed batch or approve a new
    /// SHA. The existing admission path fetches fresh diff metadata and preserves
    /// pool, quota, focus, and pause policy.
    pub fn supersede_review_batches_for_head(&self, root: &str, pr_url: &str, head: &str) -> Result<usize> {
        self.supersede_review_batches_for_head_inner(root, pr_url, head, None)
    }

    fn supersede_review_batches_for_head_inner(
        &self,
        root: &str,
        pr_url: &str,
        head: &str,
        dispatch: Option<(&str, i64)>,
    ) -> Result<usize> {
        ensure!(!head.is_empty(), "cannot supersede reviews with an unknown PR head");
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let enabled: Option<String> = tx
            .query_row("SELECT value FROM metadata WHERE key = ?1", [FLAG], |row| row.get(0))
            .optional()?;
        if enabled.as_deref() == Some("false") {
            return Ok(0);
        }
        let (stored_head, generation): (Option<String>, i64) = tx.query_row(
            "SELECT pr_head_sha, pr_head_observation_generation FROM tasks WHERE id = ?1",
            [root],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if let Some((_, expected)) = dispatch {
            ensure!(
                generation == expected,
                "PR observation changed during review head check; retry dispatch"
            );
        } else if stored_head.as_deref() != Some(head) {
            // A newer observation won while the head event was in flight.
            return Ok(0);
        }
        let batches: Vec<(String, String, Option<String>)> = {
            let mut stmt = tx.prepare(
                "SELECT id, pr_url, producing_work_item_id FROM pr_review_batches WHERE cycle_root_id = ?1
                 AND phase = 'pre_merge' AND target_sha != ?2 AND status NOT IN ('completed', 'failed')",
            )?;
            stmt.query_map(params![root, head], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut pending = PendingEvents::new();
        let now = now_string();
        let mut retired = 0;
        for (batch_id, batch_pr, producer) in batches {
            if dispatch.is_some_and(|(id, _)| id != batch_id) || !crate::merge_evidence::same_binding(&batch_pr, pr_url)
            {
                continue;
            }
            let executions: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT e.id FROM work_executions e JOIN pr_review_batch_members m ON m.execution_id = e.id
                     WHERE m.batch_id = ?1 AND e.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')",
                )?;
                stmt.query_map([&batch_id], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            tx.execute(
                "UPDATE pr_review_batches SET status = 'failed', completed_at = ?2, updated_at = ?2,
                 quota_parked_reason = NULL, quota_parked_until = NULL WHERE id = ?1",
                params![batch_id, now],
            )?;
            crate::task_status_audit::abandon(
                &tx,
                crate::task_status_audit::AbandonCause {
                    code: "review_batch_superseded",
                    path: "supersede_review_batches_for_head",
                    detail: "PR head moved; stale review members cancelled and current-head admission queued",
                    actor: "engine",
                },
                "UPDATE work_executions SET status = 'abandoned', finished_at = ?2
                 WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)
                 AND status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')",
                params![batch_id, now],
            )?;
            for id in executions {
                stage_execution_terminal(&mut pending, &tx, &id, root)?;
            }
            tx.execute(
                "UPDATE pr_review_batch_members SET status = 'failed', terminal_at = ?2, updated_at = ?2
                 WHERE batch_id = ?1 AND status IN ('pending', 'running')",
                params![batch_id, now],
            )?;
            tx.execute(
                "UPDATE worker_proposals SET state = 'superseded', decided_by = 'policy', decided_at = ?2,
                 decision_reason = 'PR head moved before review completed'
                 WHERE kind = 'review_verdict' AND state = 'proposed'
                 AND json_extract(payload_json, '$.batch_id') = ?1",
                params![batch_id, now],
            )?;
            queue_current_head_review(&tx, root, pr_url)?;
            if let Some(producer) = producer {
                crate::review_batches::record_awaited_review_head_in_tx(&tx, &producer, head)?;
                queue_current_head_review(&tx, &producer, pr_url)?;
            }
            tracing::info!(batch_id, head, "superseded review batch after PR head changed");
            retired += 1;
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(retired)
    }
}

fn queue_current_head_review(tx: &rusqlite::Transaction<'_>, item: &str, pr_url: &str) -> Result<()> {
    crate::workitems::upsert_refreshing_work_item_attention_in_tx(
        tx,
        item,
        crate::PR_REVIEW_ADMISSION_DEFERRED_ATTENTION_KIND,
        "Automated reviewer: current-head review queued",
        &format!(
            "The head of {pr_url} changed before its review completed. The old review was superseded; automatic review of the current head is queued for admission."
        ),
    )
}

#[cfg(test)]
mod tests;
