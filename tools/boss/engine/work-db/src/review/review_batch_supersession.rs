//! Retire frozen review targets at dispatch and at existing PR-head observations.
use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};
use boss_protocol::{ReviewBatchPhase, ReviewBatchStatus};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::{PendingEvents, WorkDb, commit_and_publish, now_string, stage_execution_terminal};

const FLAG: &str = "review_batch_head_freshness";

/// Outcome of the pre-start PR head freshness check for a review member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewHeadCheck {
    /// The target head is still live (or the check does not apply).
    Proceed,
    /// The review batch (and this member execution) is already terminal or was
    /// retired because the PR head moved or the PR closed/merged.
    Retired { reason: String },
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Final dispatch check, including quota readmission and resumed launches.
    ///
    /// Returns:
    /// - `Ok(ReviewHeadCheck::Proceed)` when the review target is still live.
    /// - `Ok(ReviewHeadCheck::Retired { .. })` when the batch was retired (head
    ///   moved, PR merged/closed, or already terminal).
    /// - `Err(_)` for retryable freshness failures (GitHub read failure,
    ///   unknown head, or concurrent observation-generation change during the
    ///   read). Callers route errors through pre-start retry/backoff rather
    ///   than terminally failing the reviewer.
    pub async fn check_review_batch_head_before_start(
        &self,
        execution_id: &str,
        retire_ended_pr: bool,
    ) -> Result<ReviewHeadCheck> {
        if self.get_metadata(FLAG)?.as_deref() == Some("false") {
            return Ok(ReviewHeadCheck::Proceed);
        }
        let Some(member) = self.review_batch_member_for_execution(execution_id)? else {
            return Ok(ReviewHeadCheck::Proceed);
        };
        let batch = self.review_batch(&member.batch_id)?.context("review batch missing")?;
        if batch.phase != ReviewBatchPhase::PreMerge {
            return Ok(ReviewHeadCheck::Proceed);
        }
        if matches!(batch.status, ReviewBatchStatus::Completed | ReviewBatchStatus::Failed)
            || self.get_execution(execution_id)?.status.is_terminal()
        {
            return Ok(ReviewHeadCheck::Retired {
                reason: "review batch or member is already terminal".into(),
            });
        }
        let generation = self.pr_head_observation_generation(&batch.cycle_root_id)?;
        let observation = crate::pr_state::bounded_inspect(
            self.pr_state_checker.clone(),
            &batch.pr_url,
            crate::pr_state::PR_QUERY_TIMEOUT,
        )
        .await?;
        if retire_ended_pr && observation.open_state != crate::PrOpenState::Open {
            let reason = ended_pr_review_reason(observation.open_state);
            self.fail_pre_merge_review_batches_for_ended_pr(&batch.cycle_root_id, &batch.pr_url, Some(reason))?;
            return Ok(ReviewHeadCheck::Retired { reason: reason.into() });
        }
        let head = observation
            .head_sha
            .filter(|sha| !sha.is_empty())
            .context("review PR head is unknown")?;
        self.supersede_review_batches_for_head_inner(
            &batch.cycle_root_id,
            &batch.pr_url,
            &head,
            Some((&batch.id, generation)),
            None,
        )?;
        if head != batch.target_sha {
            return Ok(ReviewHeadCheck::Retired {
                reason: format!("review batch superseded by PR head {head}"),
            });
        }
        // An event may have retired this member while the network read ran.
        if self.get_execution(execution_id)?.status.is_terminal() {
            return Ok(ReviewHeadCheck::Retired {
                reason: "review member was retired".into(),
            });
        }
        Ok(ReviewHeadCheck::Proceed)
    }

    /// Bounded live inspection of `pr_url`'s open/merged/closed state using the
    /// configured [`crate::PrStateChecker`].
    pub async fn inspect_review_pr_open_state(&self, pr_url: &str) -> Result<crate::PrOpenState> {
        let observation =
            crate::pr_state::bounded_inspect(self.pr_state_checker.clone(), pr_url, crate::pr_state::PR_QUERY_TIMEOUT)
                .await?;
        Ok(observation.open_state)
    }

    /// Local-only pre-start check for a pre-merge `pr_review`: when the review
    /// execution/batch is already terminal, or its owning work item / cycle
    /// root has already finished (`done`, `archived`, or deleted), retire the
    /// review quietly without network calls, attention items, or card blocks.
    ///
    /// Returns `Ok(Some((pr_url, reason)))` when retired, `Ok(None)` when live.
    pub fn retire_pre_merge_pr_review_if_already_ended(
        &self,
        execution_id: &str,
    ) -> Result<Option<(Option<String>, String)>> {
        let execution = self.get_execution(execution_id)?;
        if execution.kind != boss_protocol::ExecutionKind::PrReview {
            return Ok(None);
        }
        if let Some(member) = self.review_batch_member_for_execution(execution_id)? {
            let Some(batch) = self.review_batch(&member.batch_id)? else {
                return Ok(None);
            };
            if batch.phase != ReviewBatchPhase::PreMerge {
                return Ok(None);
            }
            if execution.status.is_terminal()
                || matches!(batch.status, ReviewBatchStatus::Completed | ReviewBatchStatus::Failed)
            {
                let reason = "review batch or member is already terminal";
                self.abandon_review_member_if_unfinished(execution_id, &batch.cycle_root_id, reason)?;
                return Ok(Some((Some(batch.pr_url), reason.to_owned())));
            }
            let root = {
                let conn = self.connect()?;
                crate::query_task(&conn, &batch.cycle_root_id)?
            };
            let root_ended = root.as_ref().is_none_or(|task| {
                task.deleted_at.is_some()
                    || matches!(
                        task.status,
                        boss_protocol::TaskStatus::Done | boss_protocol::TaskStatus::Archived
                    )
            });
            if !root_ended {
                return Ok(None);
            }
            let reason = ended_card_review_reason(self.get_merge_evidence(&batch.cycle_root_id)?.is_some());
            self.fail_pre_merge_review_batches_for_ended_pr(&batch.cycle_root_id, &batch.pr_url, Some(reason))?;
            self.abandon_review_member_if_unfinished(execution_id, &batch.cycle_root_id, reason)?;
            return Ok(Some((Some(batch.pr_url), reason.to_owned())));
        }

        if execution.status.is_terminal() {
            return Ok(Some((execution.pr_url, "review execution is already terminal".into())));
        }
        let chain_root_id = self.review_cycle_root_id(&execution.work_item_id);
        let (producing, root) = {
            let conn = self.connect()?;
            (
                crate::query_task(&conn, &execution.work_item_id)?,
                crate::query_task(&conn, &chain_root_id)?,
            )
        };
        let ended = producing.as_ref().is_none_or(|task| task.deleted_at.is_some())
            || root.as_ref().is_none_or(|task| {
                task.deleted_at.is_some()
                    || matches!(
                        task.status,
                        boss_protocol::TaskStatus::Done | boss_protocol::TaskStatus::Archived
                    )
            });
        if !ended {
            return Ok(None);
        }
        let pr_url = execution
            .pr_url
            .filter(|url| !url.trim().is_empty())
            .or_else(|| {
                producing
                    .and_then(|task| task.pr_url)
                    .filter(|url| !url.trim().is_empty())
            })
            .or_else(|| root.and_then(|task| task.pr_url).filter(|url| !url.trim().is_empty()));
        let reason = ended_card_review_reason(self.get_merge_evidence(&chain_root_id)?.is_some());
        if let Some(ref url) = pr_url {
            self.cancel_single_pr_reviews_for_chain(&chain_root_id, url, reason)?;
        }
        self.cancel_single_review_if_unfinished(execution_id, reason)?;
        Ok(Some((pr_url, reason.to_owned())))
    }

    /// Retire a pre-merge `pr_review` (batch member or single-reviewer) quietly
    /// when positioning or pre-start inspection observes that its pull request
    /// has already merged or closed. Records the reason without blocking the
    /// owning card or filing an attention item.
    pub fn retire_pre_merge_pr_review_for_ended_pr(
        &self,
        execution_id: &str,
        pr_url: &str,
        open_state: crate::PrOpenState,
    ) -> Result<Option<String>> {
        if open_state == crate::PrOpenState::Open {
            return Ok(None);
        }
        let reason = ended_pr_review_reason(open_state);
        if let Some(member) = self.review_batch_member_for_execution(execution_id)? {
            let Some(batch) = self.review_batch(&member.batch_id)? else {
                return Ok(None);
            };
            if batch.phase != ReviewBatchPhase::PreMerge {
                return Ok(None);
            }
            self.fail_pre_merge_review_batches_for_ended_pr(&batch.cycle_root_id, &batch.pr_url, Some(reason))?;
            self.abandon_review_member_if_unfinished(execution_id, &batch.cycle_root_id, reason)?;
            return Ok(Some(reason.to_owned()));
        }
        let execution = self.get_execution(execution_id)?;
        if execution.kind != boss_protocol::ExecutionKind::PrReview {
            return Ok(None);
        }
        let chain_root_id = self.review_cycle_root_id(&execution.work_item_id);
        if !pr_url.trim().is_empty() {
            self.cancel_single_pr_reviews_for_chain(&chain_root_id, pr_url, reason)?;
        }
        self.cancel_single_review_if_unfinished(execution_id, reason)?;
        Ok(Some(reason.to_owned()))
    }

    fn abandon_review_member_if_unfinished(&self, execution_id: &str, cycle_root_id: &str, reason: &str) -> Result<()> {
        if self.get_execution(execution_id)?.status.is_terminal() {
            return Ok(());
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_string();
        let mut pending = PendingEvents::new();
        let changed = crate::task_status_audit::abandon(
            &tx,
            crate::task_status_audit::abandon_cause::REVIEW_BATCH_PR_ENDED,
            "UPDATE work_executions
             SET status = 'abandoned',
                 finished_at = ?2,
                 last_error = COALESCE(last_error, ?3)
             WHERE id = ?1
               AND status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')",
            params![execution_id, now, reason],
        )?;
        if changed > 0 {
            stage_execution_terminal(&mut pending, &tx, execution_id, cycle_root_id)?;
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    fn cancel_single_review_if_unfinished(&self, execution_id: &str, reason: &str) -> Result<()> {
        if self.get_execution(execution_id)?.status.is_terminal() {
            return Ok(());
        }
        let _ = self.cancel_execution_with(
            execution_id,
            crate::CancelExecutionOpts::builder()
                .reason(reason)
                .record_failure_reason(true)
                .build(),
        )?;
        Ok(())
    }

    /// Cancel stale members, including running ones, and queue durable admission
    /// of the current head. Terminal events tear down workers through the normal
    /// lifecycle. Late reports cannot advance the failed batch or approve a new
    /// SHA. The existing admission path fetches fresh diff metadata and preserves
    /// pool, quota, focus, and pause policy.
    pub fn supersede_review_batches_for_head(&self, root: &str, pr_url: &str, head: &str) -> Result<usize> {
        self.supersede_review_batches_for_head_at_generation(root, pr_url, head, None)
    }

    /// Variant of [`Self::supersede_review_batches_for_head`] carrying the
    /// `tasks.pr_head_observation_generation` observed when the caller wrote
    /// `head`. If a newer head observation or review batch admission has since
    /// advanced the generation, this call becomes a no-op so an older probe
    /// cannot retire a newer-head batch.
    pub fn supersede_review_batches_for_head_at_generation(
        &self,
        root: &str,
        pr_url: &str,
        head: &str,
        observed_generation: Option<i64>,
    ) -> Result<usize> {
        self.supersede_review_batches_for_head_inner(root, pr_url, head, None, observed_generation)
    }

    fn supersede_review_batches_for_head_inner(
        &self,
        root: &str,
        pr_url: &str,
        head: &str,
        dispatch: Option<(&str, i64)>,
        observed_generation: Option<i64>,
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
        } else {
            if let Some(expected) = observed_generation
                && generation != expected
            {
                // A newer observation or batch admission landed after this poll.
                return Ok(0);
            }
            if stored_head.as_deref() != Some(head) {
                // A newer observation won while the head event was in flight.
                return Ok(0);
            }
        }
        let batches: Vec<(String, String, String, Option<String>)> = {
            let mut stmt = tx.prepare(
                "SELECT id, pr_url, target_sha, producing_work_item_id FROM pr_review_batches WHERE cycle_root_id = ?1
                 AND phase = 'pre_merge' AND target_sha != ?2 AND status NOT IN ('completed', 'failed')",
            )?;
            stmt.query_map(params![root, head], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut pending = PendingEvents::new();
        let now = now_string();
        let mut retired = 0;
        for (batch_id, batch_pr, target_sha, producer) in batches {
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
                crate::task_status_audit::abandon_cause::REVIEW_BATCH_SUPERSEDED,
                "UPDATE work_executions SET status = 'abandoned', finished_at = ?2
                 WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)
                 AND status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')",
                params![batch_id, now],
            )?;
            tx.execute(
                "UPDATE work_runs
                 SET status = 'cancelled',
                     finished_at = COALESCE(finished_at, ?2),
                     result_summary = COALESCE(result_summary, 'PR head moved before review completed')
                 WHERE execution_id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)
                   AND (status = 'active' OR finished_at IS NULL)",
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
            let mut held_revisions: BTreeSet<String> =
                crate::held_revision_release::held_revision_ids_for_head_in_tx(&tx, root, &target_sha)?
                    .into_iter()
                    .collect();
            if let Some(producer) = producer
                && crate::query_task(&tx, &producer)?.is_some_and(|task| task.deleted_at.is_none())
            {
                held_revisions.insert(producer);
            }
            for revision_id in held_revisions {
                crate::review_batches::record_awaited_review_head_in_tx(&tx, &revision_id, head)?;
                queue_current_head_review(&tx, &revision_id, pr_url)?;
            }
            tracing::info!(batch_id, head, "superseded review batch after PR head changed");
            retired += 1;
        }
        if dispatch.is_some() && retired > 0 {
            if stored_head.as_deref() != Some(head) {
                tx.execute(
                    "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1 AND deleted_at IS NULL",
                    params![root, head],
                )?;
            } else {
                tx.execute(
                    "UPDATE tasks
                     SET pr_head_observation_generation = pr_head_observation_generation + 1
                     WHERE id = ?1 AND deleted_at IS NULL",
                    params![root],
                )?;
            }
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(retired)
    }
}

fn queue_current_head_review(tx: &rusqlite::Transaction<'_>, item: &str, pr_url: &str) -> Result<()> {
    // Missing or soft-deleted roots and producing tasks no longer need an admission marker.
    if crate::query_task(tx, item)?.is_none_or(|task| task.deleted_at.is_some()) {
        return Ok(());
    }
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

/// Record, on a revision held for review, the PR head that review is for.
///
/// A held revision is released by the batch that settles the head it pushed,
/// matched on `work_executions.revision_stop_contributed_head` (see
/// [`release_held_revision_after_terminal_batch_in_tx`] and
/// `review_verdict_apply::advance_held_revision_after_verdict_in_tx`). Both
/// completion paths stamp that column with the head the run finished at: a
/// worker's Stop boundary, and a declared delivery. That is the head at the
/// end of the run, which is not always the head a review is admitted at: the
/// pull request can move again before admission reads it, and a deferred
/// admission creates no batch to take the head from. Without this the column
/// would name a head no batch reviews, and no batch, however it was later
/// started, could find the revision again.
///
/// Admission knows both halves: the revision it is asked to review for and
/// the head it was handed, which contains everything that revision pushed.
/// So it records that head here, on the same row the release reads (the
/// revision's latest completed `revision_implementation` run). A retry after
/// the PR has moved re-points it: the batch that will settle this revision's
/// push is the one admitted at the head the PR has now, not at the head it
/// had when the revision finished. Several revisions of one cycle can
/// therefore be held for the same head, and the release takes all of them.
///
/// Nothing is written while the revision has a run that has not finished:
/// that run stamps its own head at its Stop, and the older run before it is
/// not the push under review. The column's other readers gate a live run on
/// it and never read a finished one.
pub(crate) fn record_awaited_review_head_in_tx(
    tx: &Transaction<'_>,
    revision_id: &str,
    target_sha: &str,
) -> Result<()> {
    let changed = tx.execute(
        "UPDATE work_executions
         SET revision_stop_contributed_head = ?2
         WHERE id = (
                 SELECT latest.id FROM work_executions latest
                 WHERE latest.work_item_id = ?1
                   AND latest.kind = 'revision_implementation'
                   AND latest.status = 'completed'
                 ORDER BY latest.created_at DESC, latest.id DESC LIMIT 1
               )
           AND NOT EXISTS (
                 SELECT 1 FROM work_executions unfinished
                 WHERE unfinished.work_item_id = ?1
                   AND unfinished.kind = 'revision_implementation'
                   AND unfinished.status NOT IN ('completed', 'abandoned', 'failed', 'cancelled', 'orphaned')
               )",
        params![revision_id, target_sha],
    )?;
    if changed > 0 && !target_sha.is_empty() {
        // The head is recorded now, so a review can find the revision.
        crate::held_revision_release::resolve_unplaceable_attention_in_tx(tx, revision_id)?;
    }
    Ok(())
}

fn ended_pr_review_reason(open_state: crate::PrOpenState) -> &'static str {
    match open_state {
        crate::PrOpenState::Merged => "parent PR merged",
        crate::PrOpenState::ClosedUnmerged => "PR closed unmerged",
        crate::PrOpenState::Open => "review PR is open",
    }
}

/// Reason recorded when the work item is already terminal or gone and the
/// PR itself was not inspected. Merge evidence is the only signal that the
/// PR actually merged; without it, do not claim the PR was closed.
fn ended_card_review_reason(has_merge_evidence: bool) -> &'static str {
    if has_merge_evidence {
        "parent PR merged"
    } else {
        "work item is already done, archived or deleted"
    }
}
