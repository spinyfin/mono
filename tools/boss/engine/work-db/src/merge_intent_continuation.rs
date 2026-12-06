//! Continue a merge request without manufacturing another approval.

use super::*;
use boss_protocol::MergeIntent;

pub(crate) fn migrate_review_attempts(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_intent_review_attempts (
        intent_id TEXT NOT NULL, head_sha TEXT NOT NULL, attempts INTEGER NOT NULL,
        last_attempt INTEGER NOT NULL, error_class TEXT, detail TEXT,
        PRIMARY KEY(intent_id, head_sha))",
    )?;
    Ok(())
}

/// Preserve authorization from a legacy queue entry without reviving any ended request.
pub(crate) fn adopt_queue_request(conn: &Connection, id: &str, pr: &str, head: &str) -> Result<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM merge_intents WHERE work_item_id = ?1 AND pr_url = ?2)",
        params![id, pr],
        |row| row.get(0),
    )?;
    if !exists {
        crate::merge_intent::record_merge_intent_in_tx(conn, id, pr, Some(head))?;
    }
    Ok(())
}

/// End the merge request in the same transaction as a definitive repair stop.
pub(crate) fn pause_for_review(conn: &Connection, id: &str, reason: &'static str, detail: &str) -> Result<()> {
    let intent: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT mi.id, COALESCE(NULLIF(t.pr_head_sha, ''), mi.approved_head_sha)
             FROM merge_intents mi
             LEFT JOIN tasks t ON t.id = mi.work_item_id
             WHERE mi.work_item_id = ?1 AND mi.status = 'active'",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((intent, decided_head_sha)) = intent {
        crate::merge_intent::end_by_id(
            conn,
            &intent,
            &MergeIntentEnd {
                status: boss_protocol::MERGE_INTENT_NEEDS_REVIEW,
                reason,
                detail: Some(detail.to_owned()),
                decided_head_sha,
            },
        )?;
    }
    Ok(())
}

fn current_task_pr_head_sha(conn: &Connection, work_item_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT NULLIF(TRIM(pr_head_sha), '') FROM tasks WHERE id = ?1",
            [work_item_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

/// Provenance of a CI-fix budget exhaustion pause so branch-CI exhaustion and
/// merge-queue exhaustion record distinct merge-intent reasons atomically with
/// the task's `blocked: ci_failure_exhausted` transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CiBudgetExhaustionSource {
    BranchCi,
    MergeQueue,
}

/// Resolve the head that owns a queue failure, including legacy task schemas.
pub(crate) fn queue_failure_head(
    conn: &Connection,
    work_item_id: &str,
    intent: &MergeIntent,
) -> Result<Option<String>> {
    let task_head = if crate::schema_init::table_has_column(conn, "tasks", "github_dequeue_head_sha")? {
        conn.query_row(
            "SELECT COALESCE(NULLIF(TRIM(github_dequeue_head_sha), ''), NULLIF(TRIM(pr_head_sha), ''))
                 FROM tasks WHERE id = ?1",
            [work_item_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten()
    } else {
        current_task_pr_head_sha(conn, work_item_id)?
    };
    Ok(task_head
        .or_else(|| intent.decided_head_sha.clone())
        .or_else(|| intent.approved_head_sha.clone()))
}

/// Pause the merge request on `id` because PR or merge-queue checks failed
/// with the CI-fix budget exhausted, stamping the failing head SHA so the
/// block is tied to that head. When a prior head on the same unresolved
/// failure episode already ended the request for CI-budget exhaustion, refresh
/// its reason, detail, and `decided_head_sha` to match `source` and the newly
/// failing head.
pub(crate) fn pause_for_ci_budget_exhausted(
    conn: &Connection,
    id: &str,
    source: CiBudgetExhaustionSource,
) -> Result<()> {
    let (reason, default_detail, task_head) = match source {
        CiBudgetExhaustionSource::BranchCi => (
            boss_protocol::MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED,
            boss_protocol::MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED,
            current_task_pr_head_sha(conn, id)?,
        ),
        CiBudgetExhaustionSource::MergeQueue => (
            boss_protocol::MERGE_INTENT_REASON_QUEUE_CI_BUDGET_EXHAUSTED,
            boss_protocol::MERGE_INTENT_DETAIL_QUEUE_CI_BUDGET_EXHAUSTED,
            None,
        ),
    };
    if let Some(active) = crate::merge_intent::query_intent(conn, "work_item_id = ?1 AND status = 'active'", [id])? {
        let decided_head_sha = match source {
            CiBudgetExhaustionSource::BranchCi => task_head,
            CiBudgetExhaustionSource::MergeQueue => queue_failure_head(conn, id, &active)?,
        };
        crate::merge_intent::end_by_id(
            conn,
            &active.id,
            &MergeIntentEnd {
                status: boss_protocol::MERGE_INTENT_NEEDS_REVIEW,
                reason,
                detail: Some(default_detail.to_owned()),
                decided_head_sha,
            },
        )?;
        return Ok(());
    }
    if let Some(ended) =
        crate::merge_intent::query_intent(conn, "work_item_id = ?1 AND on_card = 1 AND status != 'active'", [id])?
        && ended.is_ci_budget_exhausted()
    {
        let detail = match source {
            CiBudgetExhaustionSource::BranchCi if ended.is_branch_ci_budget_exhausted() => {
                ended.detail.as_deref().unwrap_or(default_detail)
            }
            _ => default_detail,
        };
        let decided_head_sha = match source {
            CiBudgetExhaustionSource::BranchCi => task_head,
            CiBudgetExhaustionSource::MergeQueue => queue_failure_head(conn, id, &ended)?,
        };
        conn.execute(
            "UPDATE merge_intents
             SET reason = ?2,
                 detail = ?3,
                 decided_head_sha = COALESCE(?4, decided_head_sha)
             WHERE id = ?1 AND on_card = 1",
            params![ended.id, reason, detail, decided_head_sha],
        )?;
    }
    Ok(())
}

/// Clear an `on_card` CI-budget-exhausted ended merge request when PR-branch
/// checks are clean. Branch-CI exhaustion always clears; merge-queue CI-budget
/// declines stay on the card while the PR remains on the dequeued head, and
/// clear once the PR head has moved past `decided_head_sha`.
pub(crate) fn clear_ci_budget_exhausted_on_clean_pr_head(conn: &Connection, work_item_id: &str) -> Result<bool> {
    let current_head = current_task_pr_head_sha(conn, work_item_id)?;
    reconcile_ci_budget_on_pr_poll(conn, work_item_id, current_head.as_deref(), "success")
}

/// Remove a CI-budget-exhausted ended merge request from the card once CI has
/// passed or the CI-fix budget has been refreshed.
///
/// Clearing on a budget raise, reset, retry, or successful remediation is
/// intentional even while the same head still fails: the "budget is spent"
/// sentence is no longer true. The next fail poll re-stamps a pause if the
/// extra attempts are used up. A later green poll, or the read projection,
/// is not required to take the sentence off first.
pub(crate) fn clear_ci_budget_exhausted_on_card(conn: &Connection, work_item_id: &str) -> Result<bool> {
    let Some(ended) = crate::merge_intent::query_intent(
        conn,
        "work_item_id = ?1 AND on_card = 1 AND status != 'active'",
        [work_item_id],
    )?
    else {
        return Ok(false);
    };
    if !ended.is_ci_budget_exhausted() {
        return Ok(false);
    }
    Ok(conn.execute(
        "UPDATE merge_intents SET on_card = 0 WHERE id = ?1 AND on_card = 1",
        [&ended.id],
    )? > 0)
}

/// Re-evaluate an `on_card` CI-budget-exhausted merge request when a PR poll
/// observes `pr_head_sha` and `ci_required_state`:
/// - `success`: clear `on_card` (for merge-queue declines, once the PR head has
///   moved past the dequeued head).
/// - `fail`: clear `on_card` if the budget was raised above `ci_attempts_used`;
///   otherwise advance `decided_head_sha` to `pr_head_sha` so the block tracks
///   the currently failing head.
pub(crate) fn reconcile_ci_budget_on_pr_poll(
    conn: &Connection,
    work_item_id: &str,
    pr_head_sha: Option<&str>,
    ci_required_state: &str,
) -> Result<bool> {
    let Some(ended) = crate::merge_intent::query_intent(
        conn,
        "work_item_id = ?1 AND on_card = 1 AND status != 'active'",
        [work_item_id],
    )?
    else {
        return Ok(false);
    };
    if !ended.is_ci_budget_exhausted() {
        return Ok(false);
    }
    let head = pr_head_sha.map(str::trim).filter(|s| !s.is_empty());
    let decided = ended
        .decided_head_sha
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match ci_required_state {
        "success" => {
            // Queue-budget declines stay on the card while the PR is still
            // on the dequeued head, even when branch CI is green. Branch-CI
            // exhaustion always clears on green: the task's
            // `blocked: ci_failure_exhausted` scalar is shared with ordinary
            // PR-branch exhaustion and is not queue provenance.
            let should_clear = if ended.is_queue_ci_budget_exhausted() {
                head.is_some() && decided != head
            } else {
                true
            };
            if should_clear {
                return Ok(conn.execute(
                    "UPDATE merge_intents SET on_card = 0 WHERE id = ?1 AND on_card = 1",
                    [&ended.id],
                )? > 0);
            }
            Ok(false)
        }
        "fail" => {
            let used = crate::blocking::ci_attempts_used_in(conn, work_item_id)?;
            let budget = crate::blocking::effective_ci_budget_in(conn, work_item_id)?;
            let budget_refreshed = used > 0 && used < budget;
            if budget_refreshed {
                return Ok(conn.execute(
                    "UPDATE merge_intents SET on_card = 0 WHERE id = ?1 AND on_card = 1",
                    [&ended.id],
                )? > 0);
            }
            if let Some(head) = head
                && (decided != Some(head) || !ended.is_branch_ci_budget_exhausted())
            {
                let detail = if ended.is_branch_ci_budget_exhausted() {
                    ended
                        .detail
                        .as_deref()
                        .unwrap_or(boss_protocol::MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED)
                } else {
                    boss_protocol::MERGE_INTENT_DETAIL_CI_BUDGET_EXHAUSTED
                };
                return Ok(conn.execute(
                    "UPDATE merge_intents
                     SET decided_head_sha = ?2,
                         reason = ?3,
                         detail = ?4
                     WHERE id = ?1 AND on_card = 1",
                    params![
                        ended.id,
                        head,
                        boss_protocol::MERGE_INTENT_REASON_CI_FAILURE_EXHAUSTED,
                        detail,
                    ],
                )? > 0);
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Claim one assessment per head and backoff window, including across restarts.
    pub fn claim_merge_repair_review(&self, intent_id: &str, head: &str) -> Result<Option<i64>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let count = tx
            .query_row(
                "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt)
             VALUES (?1, ?2, 1, unixepoch())
             ON CONFLICT(intent_id, head_sha) DO UPDATE SET attempts = attempts + 1, last_attempt = unixepoch()
             WHERE attempts < 4 AND last_attempt <= unixepoch() - 60 * attempts
             RETURNING attempts",
                params![intent_id, head],
                |row| row.get(0),
            )
            .optional()?;
        tx.commit()?;
        Ok(count)
    }

    pub fn record_merge_repair_review_failure(
        &self,
        intent_id: &str,
        head: &str,
        class: &str,
        detail: &str,
    ) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE merge_intent_review_attempts SET error_class = ?4, detail = ?3
                      WHERE intent_id = ?1 AND head_sha = ?2",
            params![intent_id, head, detail, class],
        )?;
        conn.execute(
            "UPDATE merge_intents SET detail = ?2 WHERE id = ?1 AND status = 'active'",
            params![
                intent_id,
                format!("Merge requested: repair review temporarily unavailable; retrying ({detail})")
            ],
        )?;
        Ok(())
    }
    /// Persist a repair-review concern, keep the standing merge request held
    /// for `head`, and raise a plain-language decision chore atomically.
    pub fn hold_merge_intent_after_review(&self, intent_id: &str, head: &str, detail: &str) -> Result<()> {
        let _ = self.hold_merge_intent_for_owner_decision(intent_id, Some(head), detail, true)?;
        Ok(())
    }

    pub fn end_merge_intent_after_structured_review(
        &self,
        intent_id: &str,
        head: &str,
        review: &boss_protocol::MergeRepairReview,
    ) -> Result<()> {
        anyhow::ensure!(review.is_valid(), "invalid compact repair review");
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let detail = serde_json::to_string(review)?;
        tx.execute(
            "UPDATE merge_intent_review_attempts SET error_class = NULL, detail = ?3
             WHERE intent_id = ?1 AND head_sha = ?2",
            params![intent_id, head, detail],
        )?;
        crate::merge_intent::end_by_id(
            &tx,
            intent_id,
            &MergeIntentEnd {
                status: boss_protocol::MERGE_INTENT_NEEDS_REVIEW,
                reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
                detail: Some(format!("Review before merging: {}", review.summary)),
                decided_head_sha: Some(head.to_owned()),
            },
        )?;
        tx.commit()?;
        Ok(())
    }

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
        let changed = crate::merge_conflict_merging::release_to_standing_intent(&tx, intent)?;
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

    /// Legacy conflict continuations must also honor a withdrawn merge request.
    pub fn merge_intent_ended(&self, id: &str, pr_url: &str) -> Result<bool> {
        let conn = self.connect()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM merge_intents WHERE work_item_id = ?1 AND pr_url = ?2)
             AND NOT EXISTS(SELECT 1 FROM merge_intents WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active')",
            params![id, pr_url],
            |row| row.get(0),
        )?)
    }

    /// Pending attempts and unfinished linked revisions can still publish a receipt.
    pub fn merge_intent_repair_pending(&self, intent: &MergeIntent) -> Result<bool> {
        let conn = self.connect()?;
        let conflict_owed: bool = conn.query_row(
            "SELECT last_dequeue_reason = 'merge_conflict'
                AND last_dequeue_at > unixepoch() - 600
                AND NOT EXISTS(SELECT 1 FROM conflict_resolutions a
                    WHERE a.work_item_id = merge_intents.work_item_id AND a.pr_url = merge_intents.pr_url
                    AND CAST(a.finished_at AS INTEGER) >= last_dequeue_at)
             FROM merge_intents WHERE id = ?1",
            [&intent.id],
            |row| Ok(row.get::<_, Option<bool>>(0)?.unwrap_or(false)),
        )?;
        if conflict_owed {
            return Ok(true);
        }
        for table in ["conflict_resolutions", "ci_remediations"] {
            let pending: bool = conn.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {table} a
                 WHERE a.work_item_id = ?1 AND a.pr_url = ?2
                   AND CAST(a.created_at AS INTEGER) >= CAST(?3 AS INTEGER)
                   AND (a.status IN ('pending', 'running') OR EXISTS (
                     SELECT 1 FROM tasks t WHERE t.id = a.revision_task_id
                       AND t.status IN ('todo', 'active', 'in_review')
                       AND NOT EXISTS(SELECT 1 FROM work_executions e
                           WHERE e.work_item_id = t.id AND e.status = 'completed'))))"
                ),
                params![intent.work_item_id, intent.pr_url, intent.requested_at],
                |row| row.get(0),
            )?;
            if pending {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A repair must name the current commit, not merely have run sometime
    /// since approval. Publication completion copies the confirmed commit onto
    /// an attempt even when the poller retired it before the revision finished.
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
                           OR NULLIF(a.head_sha_after, '') = ?4))"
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
            "UPDATE merge_intents SET automatic_merges = CASE WHEN decided_head_sha = ?2
                THEN automatic_merges ELSE 0 END, decided_head_sha = ?2, detail = ?3
             WHERE id = ?1 AND status = 'active'",
            params![intent_id, head, format!("Merge requested: {detail}")],
        )? > 0)
    }
}
