//! Continue a merge request without manufacturing another approval.

use crate::*;
use boss_protocol::MergeIntent;

pub(crate) const REVIEW_FIX_REVIEW_PREFIX: &str = "Review updated commits before merging:";
pub(crate) const DELTA_REVIEW_ERROR_CLASS: &str = "awaiting_delta_review";
pub(crate) const DELTA_REVIEW_APPROVED_ERROR_CLASS: &str = "delta_review_approved";
pub(crate) const DELTA_REVIEW_IN_PROGRESS_DETAIL: &str = "Merge requested: running AI review on automatic fix";
pub(crate) const REVIEW_FIX_UNCHANGED_DETAIL: &str =
    "The unchanged review-fix push does not resolve the findings; an authored fix or a clean review is required.";
pub(crate) const REVIEW_FIX_REVIEW_HOLD_DETAIL: &str =
    "The review-fix merge request remains held while the automatic review of this head is outstanding.";
pub(crate) const REVIEW_FIX_CARD_HOLD_DETAIL: &str = "The review-fix merge request remains held while a card hold, unanswered decision, review, or repair is outstanding.";

pub(crate) fn is_review_fix_hold(detail: &str) -> bool {
    matches!(detail, REVIEW_FIX_REVIEW_HOLD_DETAIL | REVIEW_FIX_CARD_HOLD_DETAIL)
}

const REVIEW_FIX_SETTLEMENT_METADATA_KEY: &str = "merge_intent_review_fix_settlement";

pub(crate) fn review_fix_settlement_enabled_in(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = ?1), 1)",
        [REVIEW_FIX_SETTLEMENT_METADATA_KEY],
        |row| row.get(0),
    )?)
}

/// Transactional form shared by settlement and completion-time approval.
fn merge_intent_repair_pending_in(conn: &Connection, intent: &MergeIntent) -> Result<bool> {
    // A conflict nothing has resolved yet holds the request: merging the
    // same head again, or ending the request because that head is
    // unchanged, are both wrong until the fix lands.
    if crate::merge_conflict_handoff::owed_fix_on(conn, &intent.work_item_id)?.is_some() {
        return Ok(true);
    }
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
    if crate::merge_freshness::update_in_flight_on(conn, intent)? {
        return Ok(true);
    }
    let settlement_enabled = review_fix_settlement_enabled_in(conn)?;
    let unfinished_revision_sql = if settlement_enabled {
        "(t.status IN ('todo', 'active')
          OR (t.status = 'in_review'
              AND EXISTS(SELECT 1 FROM work_executions live_e
                  WHERE live_e.work_item_id = t.id
                    AND live_e.status IN ('queued', 'ready', 'waiting_dependency', 'claimed', 'running', 'waiting_human'))))"
    } else {
        "t.status IN ('todo', 'active', 'in_review')"
    };
    for table in ["conflict_resolutions", "ci_remediations"] {
        let pending: bool = conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {table} a
             WHERE a.work_item_id = ?1 AND a.pr_url = ?2
               AND CAST(a.created_at AS INTEGER) >= CAST(?3 AS INTEGER)
               AND (a.status IN ('pending', 'running') OR EXISTS (
                 SELECT 1 FROM tasks t WHERE t.id = a.revision_task_id
                   AND {unfinished_revision_sql}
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
    let review_fix_pending: bool = conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM tasks t
             WHERE {findings}
               AND {unfinished_revision_sql}
               AND NOT EXISTS(SELECT 1 FROM work_executions e
                   WHERE e.work_item_id = t.id AND e.status = 'completed'))",
            findings = crate::merge_intent_repair_evidence::findings_revision_in_request(),
        ),
        params![intent.work_item_id, intent.requested_at],
        |row| row.get(0),
    )?;
    Ok(review_fix_pending)
}

/// Active human/unknown-origin merge request whose `target_sha` was pushed by
/// an automatic merge-flow remediation (conflict resolution, rebase, CI fix,
/// or an active `awaiting_delta_review` hold).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveMergeRemediationReviewScope {
    pub intent_id: String,
    pub approved_head_sha: String,
    pub target_sha: String,
}

/// Observed state of the AI delta review batch for `(intent_id, head)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeIntentDeltaReviewStatus {
    /// No batch has been dispatched for this head yet (or a prior batch became stale).
    NotDispatched,
    /// A pre-merge review batch for this head is currently collecting/supervising/applying.
    InFlight { batch_id: String },
    /// The dispatched delta review batch completed cleanly (zero blocking findings).
    CompletedClean { batch_id: String },
    /// The dispatched delta review batch completed with blocking findings.
    CompletedWithFindings { batch_id: String },
    /// The dispatched delta review batch failed; `attempts` is how many dispatches ran on this head.
    Failed { batch_id: String, attempts: i64 },
}

/// Whether a `completed_with_findings` delta review still has work in flight,
/// has stalled with unresolved findings, or has been fully dispositioned as
/// not blocking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeIntentDeltaFindingsWait {
    /// A findings revision or scope-gate question is still open.
    Waiting,
    /// The findings revision finished without a new head, and nothing remains
    /// to answer; the owner needs to act.
    Unresolved,
    /// Every finding was dropped or filed as follow-up work.
    AllNonBlocking,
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

/// Finding scope and revision provenance collected for automatic pre-merge
/// review-finding revisions created while a human's merge request was held.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeIntentReviewFixContext {
    /// Repository-relative file paths named by the findings that triggered
    /// every review-finding revision since the merge request. Empty if any
    /// review-finding revision lacks identifiable finding files (fail closed).
    pub finding_files: Vec<String>,
    /// Short human-readable finding titles/summaries.
    pub finding_summaries: Vec<String>,
}

/// Extract `**File:** \`path\`` and `### [severity] title` entries from a
/// rendered review-finding revision description (fallback when no structured
/// `worker_proposals` row is attached).
fn parse_findings_from_description(description: &str) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut titles = Vec::new();
    for line in description.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("### [")
            && let Some((_, title)) = rest.split_once("] ")
        {
            let title = title.trim();
            if !title.is_empty() {
                titles.push(title.to_owned());
            }
        }
        if let Some(rest) = trimmed.strip_prefix("**File:** `")
            && let Some((path, _)) = rest.split_once('`')
        {
            let path = path.trim();
            if !path.is_empty() {
                files.push(path.to_owned());
            }
        }
    }
    (files, titles)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Claim one assessment per head and backoff window, including across restarts.
    pub fn claim_merge_repair_review(&self, intent_id: &str, head: &str) -> Result<Option<i64>> {
        Ok(self
            .claim_merge_repair_review_with_snapshot_recovery(intent_id, head, false)?
            .map(|(attempt, _)| attempt))
    }

    /// Missing main evidence is infrastructure work, never a review verdict.
    /// Keep its retry state durable with a backoff capped at fifteen minutes.
    /// The bool result identifies a snapshot retry, which must not consume the
    /// semantic review's three-attempt allowance.
    pub fn claim_merge_repair_review_with_snapshot_recovery(
        &self,
        intent_id: &str,
        head: &str,
        recover: bool,
    ) -> Result<Option<(i64, bool)>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let count = tx
            .query_row(
                "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt)
             VALUES (?1, ?2, 1, unixepoch())
             ON CONFLICT(intent_id, head_sha) DO UPDATE SET
               attempts = CASE WHEN error_class = 'main_snapshot' AND NOT ?3 THEN 1 ELSE attempts + 1 END,
               last_attempt = unixepoch()
             WHERE (attempts < 4 OR error_class = 'main_snapshot')
               AND last_attempt <= unixepoch() - 60 * min(attempts, 15)
             RETURNING attempts, coalesce(error_class = 'main_snapshot' AND ?3, 0)",
                params![intent_id, head, recover],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        tx.commit()?;
        Ok(count)
    }

    /// The attempt already claimed for `head`, without claiming another. Used
    /// to apply a background result, which belongs to that attempt.
    pub fn merge_repair_review_attempt(
        &self,
        intent_id: &str,
        head: &str,
        recover: bool,
    ) -> Result<Option<(i64, bool)>> {
        self.query_opt(
            "SELECT attempts, coalesce(error_class = 'main_snapshot' AND ?3, 0)
                   FROM merge_intent_review_attempts WHERE intent_id = ?1 AND head_sha = ?2",
            params![intent_id, head, recover],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    }

    /// Count a review execution that started without going through the claim.
    pub fn count_merge_repair_review_attempt(&self, intent_id: &str, head: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE merge_intent_review_attempts SET attempts = attempts + 1, last_attempt = unixepoch()
              WHERE intent_id = ?1 AND head_sha = ?2",
            params![intent_id, head],
        )?;
        Ok(())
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
            "UPDATE merge_intent_review_attempts SET error_class = ?4, detail = ?3,
                 attempts = CASE WHEN error_class = 'main_snapshot' AND ?4 != 'main_snapshot' THEN 1 ELSE attempts END
                      WHERE intent_id = ?1 AND head_sha = ?2",
            params![intent_id, head, detail, class],
        )?;
        // Some main-check failures never clear by themselves, so do not tell
        // the owner they are temporary.
        let shown = if class == "main_snapshot" {
            format!("Merge requested: Boss cannot yet check the rebase against main; retrying ({detail})")
        } else {
            format!("Merge requested: repair review temporarily unavailable; retrying ({detail})")
        };
        conn.execute(
            "UPDATE merge_intents SET detail = ?2 WHERE id = ?1 AND status = 'active'",
            params![intent_id, shown],
        )?;
        Ok(())
    }

    /// The main evidence was obtained and checked, so later failures are
    /// ordinary review failures with a fresh three-attempt allowance.
    pub fn clear_main_snapshot_requirement(&self, intent_id: &str, head: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE merge_intent_review_attempts SET error_class = NULL, detail = NULL, attempts = 1
              WHERE intent_id = ?1 AND head_sha = ?2 AND error_class = 'main_snapshot'",
            params![intent_id, head],
        )?;
        self.connect()?.execute(
            "UPDATE merge_intents SET reason = NULL, detail = NULL WHERE id = ?1 AND status = 'active' AND reason = 'waiting_for_main_snapshot'",
            [intent_id],
        )?;
        Ok(())
    }

    /// Project a pending snapshot as its actual gate rather than stale CI state.
    pub fn record_merge_main_snapshot_wait(&self, intent_id: &str, head: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE merge_intents SET reason = 'waiting_for_main_snapshot'
             WHERE id = ?1 AND status = 'active' AND EXISTS (
                 SELECT 1 FROM merge_intent_review_attempts WHERE intent_id = ?1 AND head_sha = ?2 AND error_class = 'main_snapshot')",
            params![intent_id, head],
        )?;
        Ok(())
    }
    /// Persist a repair-review concern, keep the standing merge request held
    /// for `head`, and raise a plain-language decision chore atomically.
    pub fn hold_merge_intent_after_review(&self, intent_id: &str, head: &str, detail: &str) -> Result<()> {
        let _ = self.hold_merge_intent_for_owner_decision(
            intent_id,
            Some(head),
            crate::merge_intent_decision::MergeDecisionCause::RepairDiffFlagged,
            detail,
            true,
        )?;
        Ok(())
    }

    /// Persist a structured repair-review finding, keep the standing merge
    /// request held for `head`, and raise a plain-language decision chore
    /// atomically.
    pub fn hold_merge_intent_after_structured_review(
        &self,
        intent_id: &str,
        head: &str,
        review: &boss_protocol::MergeRepairReview,
    ) -> Result<()> {
        anyhow::ensure!(review.is_valid(), "invalid compact repair review");
        let mut review = review.clone();
        if review.items.is_empty() && review.primary_concern.as_deref().map(str::trim) == Some(review.detail.trim()) {
            // A fallback review stores the raw comparison failure in both
            // fields. Restate the concern before normalizing so the raw
            // detail survives for the details window instead of being
            // discarded as a duplicate of the headline.
            review.primary_concern = review
                .primary_concern
                .as_deref()
                .map(crate::merge_popover::sanitize_cause);
        }
        let review = review.normalized();
        let detail_json = serde_json::to_string(&review)?;
        let _ = crate::merge_intent_decision::hold_merge_intent_for_owner_decision_with_attempt(
            self,
            intent_id,
            Some(head),
            crate::merge_intent_decision::MergeDecisionCause::RepairDiffFlagged,
            &review.summary,
            crate::merge_intent_decision::ReviewAttemptUpdate::StructuredReviewJson(&detail_json),
        )?;
        Ok(())
    }

    /// Persist a structured review-fix significance finding, keep the standing
    /// merge request held for `head`, and raise a plain-language decision chore
    /// atomically.
    pub fn hold_merge_intent_after_structured_review_fix(
        &self,
        intent_id: &str,
        head: &str,
        review: &boss_protocol::MergeRepairReview,
    ) -> Result<()> {
        anyhow::ensure!(review.is_valid(), "invalid compact repair review");
        let review = review.clone().normalized();
        let detail_json = serde_json::to_string(&review)?;
        let card_detail = format!("{REVIEW_FIX_REVIEW_PREFIX} {}", review.summary);
        let _ = crate::merge_intent_decision::hold_merge_intent_for_owner_decision_with_attempt(
            self,
            intent_id,
            Some(head),
            crate::merge_intent_decision::MergeDecisionCause::ReviewFixDiffFlagged,
            &card_detail,
            crate::merge_intent_decision::ReviewAttemptUpdate::StructuredReviewJson(&detail_json),
        )?;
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
        // A base update's card text still explains the wait, unless this hold
        // is for a failed check or a conflict on the updated head.
        Ok(conn.execute(
            "UPDATE merge_intents SET reason = NULL,
                 detail = CASE WHEN (detail LIKE ?2 || '%' OR detail LIKE ?3 || '%')
                        AND NOT EXISTS(SELECT 1 FROM tasks t WHERE t.id = merge_intents.work_item_id
                            AND (COALESCE(t.ci_required_state, '') LIKE 'fail%'
                                OR COALESCE(t.blocked_reason, '') IN
                                    ('ci_failure', 'ci_failure_exhausted', 'merge_conflict')))
                     THEN detail ELSE 'Merge requested: waiting for automatic repairs' END
             WHERE id = ?1 AND status = 'active' AND reason = 'waiting_for_checks'",
            params![
                intent_id,
                crate::merge_freshness::MERGE_FRESHNESS_UPDATING_PREFIX,
                crate::merge_freshness::MERGE_FRESHNESS_UPDATED_PREFIX
            ],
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
        merge_intent_repair_pending_in(&*self.connect()?, intent)
    }

    /// Mirror the `merge_intent_review_fix_settlement` runtime flag into `metadata`.
    pub fn set_merge_intent_review_fix_settlement(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value
             WHERE value != excluded.value",
            params![
                REVIEW_FIX_SETTLEMENT_METADATA_KEY,
                if enabled { "true" } else { "false" }
            ],
        )?;
        Ok(())
    }

    /// Whether `merge_intent_review_fix_settlement` is enabled (defaults to `true`).
    pub fn merge_intent_review_fix_settlement_enabled(&self) -> Result<bool> {
        review_fix_settlement_enabled_in(&*self.connect()?)
    }

    /// Active standing merge request for `work_item_id` matching its bound PR, if any.
    pub fn active_merge_intent_for_work_item(&self, work_item_id: &str) -> Result<Option<MergeIntent>> {
        let conn = self.connect()?;
        let Some(pr_url): Option<String> = conn
            .query_row(
                "SELECT NULLIF(TRIM(pr_url), '') FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                [work_item_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten()
        else {
            return Ok(None);
        };
        crate::merge_intent::query_active(&conn, work_item_id, &pr_url)
    }

    /// Abandon every non-queue `pending`/`running` `ci_remediations` row for
    /// `work_item_id` whose trigger head differs from `current_head_sha`.
    pub fn abandon_stale_head_ci_remediations_for_work_item(
        &self,
        work_item_id: &str,
        reason: &str,
        current_head_sha: Option<&str>,
    ) -> Result<Vec<CiRemediation>> {
        let Some(current) = current_head_sha.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(Vec::new());
        };
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !review_fix_settlement_enabled_in(&tx)? {
            // Restore the original single-attempt writer, including its head
            // receipt semantics, when settlement is disabled.
            let active = crate::blocking::active_ci_remediations_in_tx(&tx, work_item_id)?
                .into_iter()
                .next();
            tx.rollback()?;
            drop(conn);
            let Some(active) = active else {
                return Ok(Vec::new());
            };
            if matches!(
                active.failure_kind.as_deref(),
                Some("trunk_queue_eviction" | "merge_queue_rebounce")
            ) || active.head_sha_at_trigger.trim() == current
            {
                return Ok(Vec::new());
            }
            return Ok(self
                .mark_ci_remediation_abandoned_with_head(&active.id, reason, Some(current))?
                .into_iter()
                .collect());
        }
        let active = crate::blocking::active_ci_remediations_in_tx(&tx, work_item_id)?;
        let now = now_string();
        let mut abandoned = Vec::new();
        for row in active {
            if matches!(
                row.failure_kind.as_deref(),
                Some("trunk_queue_eviction" | "merge_queue_rebounce")
            ) || row.head_sha_at_trigger.trim() == current
            {
                continue;
            }
            let pushed = crate::blocking::revision_pushed_head_for_attempt(&tx, "ci_remediations", &row.id)?;
            let recorded_after = pushed.as_deref().or(Some(current));
            let updated = tx.execute(
                "UPDATE ci_remediations
                    SET status         = 'abandoned',
                        failure_reason = ?2,
                        head_sha_after = COALESCE(NULLIF(head_sha_after, ''), ?4),
                        finished_at    = COALESCE(finished_at, ?3)
                  WHERE id = ?1 AND status IN ('pending', 'running')",
                params![row.id, reason, now, recorded_after],
            )?;
            if updated > 0 {
                crate::ci_superseded_budget::refund_in_tx(&tx, &row.id)?;
                if let Some(refreshed) = query_ci_remediation(&tx, &row.id)? {
                    abandoned.push(refreshed);
                }
            }
        }
        tx.commit()?;
        Ok(abandoned)
    }

    /// Retire clean-head attempts through the shared signal owner. The caller
    /// publishes every returned retirement after commit.
    pub fn retire_settled_remediation_attempts_for_clean_head(
        &self,
        work_item_id: &str,
        pr_url: &str,
        current_head: &str,
    ) -> Result<Vec<crate::signal_retirement::SignalRetirement>> {
        let rebase_active = self.has_active_rebase_attempt_for_pr(pr_url)?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !review_fix_settlement_enabled_in(&tx)? || current_head.trim().is_empty() {
            return Ok(Vec::new());
        }
        let clean: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND pr_url = ?2
               AND deleted_at IS NULL AND pr_head_sha = ?3
               AND pr_mergeable_state = 'mergeable' AND ci_required_state = 'success'
               AND blocked_reason IS NULL)",
            params![work_item_id, pr_url, current_head],
            |r| r.get(0),
        )?;
        if !clean {
            return Ok(Vec::new());
        }
        let mut pending = PendingEvents::new();
        let mut retired = Vec::new();
        for (ci, table) in [(true, "ci_remediations"), (false, "conflict_resolutions")] {
            if !ci && rebase_active {
                continue;
            }
            // A live writer, including a mechanical rung, owns its completion.
            let live: bool = tx.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} a
                  WHERE a.work_item_id = ?1 AND a.status IN ('pending', 'running')
                    AND EXISTS(SELECT 1 FROM work_executions e
                        WHERE e.work_item_id IN (?1, a.revision_task_id)
                        AND e.status IN ('queued', 'ready', 'waiting_dependency', 'claimed', 'running', 'waiting_human')))"),
                [work_item_id], |r| r.get(0),
            )?;
            if live {
                continue;
            }
            let previous_ci = if ci {
                crate::blocking::active_ci_remediations_in_tx(&tx, work_item_id)?
            } else {
                Vec::new()
            };
            let previous_conflicts: Vec<String> = if ci {
                Vec::new()
            } else {
                tx.prepare(
                    "SELECT id FROM conflict_resolutions WHERE work_item_id = ?1 AND status IN ('pending', 'running')",
                )?
                .query_map([work_item_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
            };
            let primary = match crate::signal_retirement::clear_resolved_signal_in_tx(
                &tx,
                &mut pending,
                work_item_id,
                pr_url,
                ci,
                "engine",
            )? {
                crate::signal_retirement::ClearResolvedSignal::Applied(result) => Some(*result),
                _ => None,
            };
            // Include older rows retired by the shared owner's sweep, as well
            // as deletion-signoff completion (which deliberately returns Nothing).
            for old in previous_ci {
                if primary
                    .as_ref()
                    .and_then(|r| r.ci_attempt.as_ref())
                    .is_some_and(|a| a.id == old.id)
                {
                    continue;
                }
                if let Some(row) = query_ci_remediation(&tx, &old.id)?
                    && !matches!(row.status.as_str(), "pending" | "running")
                {
                    retired.push(
                        crate::signal_retirement::SignalRetirement::builder()
                            .ci(true)
                            .work_item_id(work_item_id)
                            .product_id(&row.product_id)
                            .pr_url(pr_url)
                            .task_transitioned(false)
                            .ci_attempt(row)
                            .build(),
                    );
                }
            }
            for id in previous_conflicts {
                if primary
                    .as_ref()
                    .and_then(|r| r.conflict_attempt.as_ref())
                    .is_some_and(|a| a.id == id)
                {
                    continue;
                }
                if let Some(row) = query_conflict_resolution(&tx, &id)?
                    && !matches!(row.status.as_str(), "pending" | "running")
                {
                    retired.push(
                        crate::signal_retirement::SignalRetirement::builder()
                            .ci(false)
                            .work_item_id(work_item_id)
                            .product_id(&row.product_id)
                            .pr_url(pr_url)
                            .task_transitioned(false)
                            .conflict_attempt(row)
                            .build(),
                    );
                }
            }
            if let Some(result) = primary {
                retired.push(result);
            }
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(retired)
    }

    /// Whether `head` on `work_item_id` is currently governed by a settled
    /// no-op / trivial-diff review skip (`skipped_noop` or `skipped_noop_clean`).
    pub fn current_head_has_noop_review_skip(&self, work_item_id: &str, head: &str) -> Result<bool> {
        let head = head.trim();
        if head.is_empty() {
            return Ok(false);
        }
        let conn = self.connect()?;
        Ok(matches!(
            crate::review_badge::gate_outcome_at_head(&conn, work_item_id, head)?.as_deref(),
            Some(crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP | crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN)
        ))
    }

    /// Whether `intent` was durably re-approved at `head` by an automatic
    /// delta review or a trivial review-fix skip (`error_class = 'delta_review_approved'`).
    pub fn merge_intent_head_reapproved(&self, intent: &MergeIntent, head: &str) -> Result<bool> {
        let head = head.trim();
        if head.is_empty() {
            return Ok(false);
        }
        let conn = self.connect()?;
        if !review_fix_settlement_enabled_in(&conn)? {
            return Ok(false);
        }
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM merge_intent_review_attempts
                 WHERE intent_id = ?1 AND head_sha = ?2 AND error_class = ?3)",
            params![intent.id, head, DELTA_REVIEW_APPROVED_ERROR_CLASS],
            |row| row.get(0),
        )?)
    }

    /// One reason-specific authorization rule for completion and clean probes.
    pub fn merge_intent_review_fix_skip_allowed(&self, intent: &MergeIntent) -> bool {
        matches!(
            intent.reason.as_deref(),
            Some(
                boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX
                    | boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW
            )
        )
    }

    /// Approve `head` on an active `waiting_for_review_fix` (or findings-fixing
    /// `awaiting_delta_review`) human merge request when `head` was delivered
    /// by an automatic pre-merge review-finding revision and settled by a
    /// no-op / trivial-diff review skip (`skipped_noop` / `skipped_noop_clean`).
    pub fn approve_merge_intent_after_trivial_review_fix_skip(
        &self,
        work_item_id: &str,
        pr_url: &str,
        head: &str,
        skip_reason: Option<&str>,
    ) -> Result<bool> {
        let head = head.trim();
        if head.is_empty() {
            return Ok(false);
        }
        let rebase_active = self.has_active_rebase_attempt_for_pr(pr_url)?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !review_fix_settlement_enabled_in(&tx)? {
            return Ok(false);
        }
        let Some(intent_id): Option<String> = tx
            .query_row(
                "SELECT id FROM merge_intents
                 WHERE work_item_id = ?1
                   AND pr_url = ?2
                   AND status = 'active'
                   AND origin != 'automatic'
                   AND reason IN (?3, ?4)",
                params![
                    work_item_id,
                    pr_url,
                    boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
                    boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
                ],
                |row| row.get(0),
            )
            .optional()?
        else {
            return Ok(false);
        };
        let intent = crate::merge_intent::query_intent(&tx, "id = ?1", [&intent_id])?
            .expect("active intent selected in this transaction");
        if !self.merge_intent_review_fix_skip_allowed(&intent) {
            return Ok(false);
        }
        if !merge_intent_review_fix_head_accounted_in(&tx, &intent, head)? {
            return Ok(false);
        }
        let outcome = crate::review_badge::gate_outcome_at_head(&tx, work_item_id, head)?;
        if !matches!(
            outcome.as_deref(),
            Some(crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP | crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN)
        ) {
            return Ok(false);
        }
        let recorded_reason = crate::review_skip_policy::reason_at_head(&tx, work_item_id, head)?;
        let reason = skip_reason
            .or(recorded_reason.as_deref())
            .map(str::parse::<ReviewSkipReason>)
            .transpose()?;
        if reason.is_none() && outcome.as_deref() == Some(crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP) {
            // Older skip verdicts have no size evidence. Assess their authored diff.
            return Ok(false);
        }
        let trivial = reason == Some(ReviewSkipReason::TrivialDiff);
        let hold = if outcome.as_deref() != Some(crate::REVIEW_GATE_OUTCOME_SKIPPED_NOOP_CLEAN) && !trivial {
            if intent.reason.as_deref() == Some(boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW) {
                Some(REVIEW_FIX_REVIEW_HOLD_DETAIL)
            } else {
                Some(REVIEW_FIX_UNCHANGED_DETAIL)
            }
        } else if rebase_active || crate::parking::is_parked(&tx, work_item_id)? || tx.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND status = 'in_review'
                AND deleted_at IS NULL AND archived_at IS NULL AND blocked_reason IS NULL)
             OR EXISTS(SELECT 1 FROM operator_questions WHERE work_item_id IN
                (SELECT id FROM tasks WHERE id = ?1 OR parent_task_id = ?1) AND status = 'open')
             OR EXISTS(SELECT 1 FROM pr_review_scope_decisions
                WHERE work_item_id = ?1 AND answer = 'unanswered' AND holds_merge_intent = 1)
             OR EXISTS(SELECT 1 FROM tasks WHERE parent_task_id = ?1 AND deleted_at IS NULL
                AND archived_at IS NULL AND created_via LIKE 'pr_review:scope%'
                AND status NOT IN ('done', 'archived'))
             OR EXISTS(SELECT 1 FROM tasks WHERE parent_task_id = ?1 AND deleted_at IS NULL
                AND archived_at IS NULL AND kind = 'revision' AND status IN ('todo', 'active', 'blocked'))
             OR EXISTS(SELECT 1 FROM work_executions e JOIN tasks t ON t.id = e.work_item_id
                WHERE t.parent_task_id = ?1 AND t.kind = 'revision'
                AND e.status IN ('queued', 'ready', 'waiting_dependency', 'claimed', 'running', 'waiting_human'))
             OR EXISTS(SELECT 1 FROM ci_remediations WHERE work_item_id = ?1 AND status IN ('pending', 'running'))
             OR EXISTS(SELECT 1 FROM conflict_resolutions WHERE work_item_id = ?1 AND status IN ('pending', 'running'))",
            [work_item_id], |r| r.get::<_, bool>(0),
        )? || crate::review_batches::has_live_pre_merge_review_batch_in(&tx, work_item_id)?
            || merge_intent_repair_pending_in(&tx, &intent)?
        {
            Some(REVIEW_FIX_CARD_HOLD_DETAIL)
        } else { None };
        if let Some(detail) = hold {
            // Delta-review progress and failure details own their display state.
            if intent.detail.as_deref().is_some_and(|existing| {
                existing == DELTA_REVIEW_IN_PROGRESS_DETAIL
                    || existing.contains("found issues")
                    || (intent.reason.as_deref() == Some(boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
                        && !is_review_fix_hold(existing))
            }) {
                return Ok(false);
            }
            let changed = tx.execute(
                "UPDATE merge_intents SET detail = ?2 WHERE id = ?1 AND detail IS NOT ?2",
                params![intent.id, detail],
            )?;
            let mut pending = PendingEvents::new();
            if changed > 0 {
                crate::board_notifications::stage_task_board_change(&mut pending, &tx, work_item_id)?;
            }
            commit_and_publish(tx, pending, self.event_bus())?;
            return Ok(false);
        }
        let summary = match skip_reason.map(str::trim).filter(|s| !s.is_empty()) {
            Some(reason) => format!("Trivial review fix ({reason}) required no re-review."),
            None => "Trivial review fix required no re-review.".to_owned(),
        };
        let detail = format!("{}{summary}", boss_protocol::MERGE_INTENT_CONTINUED_REVIEW_FIX_PREFIX);
        let updated = tx.execute(
            "UPDATE merge_intents
             SET approved_head_sha = ?2,
                 decided_head_sha = ?2,
                 reason = NULL,
                 detail = ?3,
                 fix_owed_since = NULL,
                 automatic_merges = 0,
                 head_bounce = NULL
             WHERE id = ?1 AND status = 'active' AND reason IN (?4, ?5)",
            params![
                intent_id,
                head,
                detail,
                boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
                boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
            ],
        )?;
        if updated == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt, error_class, detail)
             VALUES (?1, ?2, 1, unixepoch(), ?3, json_object('cleared_revisions', json((SELECT json_group_array(id) FROM tasks WHERE parent_task_id = ?4 AND kind = 'revision'))))
             ON CONFLICT(intent_id, head_sha) DO UPDATE
             SET error_class = ?3, detail = excluded.detail, last_attempt = unixepoch()",
            params![intent_id, head, DELTA_REVIEW_APPROVED_ERROR_CLASS, work_item_id],
        )?;
        let mut pending = PendingEvents::new();
        if let Some(parent) =
            query_task(&tx, work_item_id)?.filter(|t| t.deleted_at.is_none() && !t.status.is_terminal())
        {
            let _ = crate::merge_intent_decision::try_resubmit_trunk_on_approval(&tx, &parent, pr_url)?;
            let parent_head: Option<String> = tx
                .query_row(
                    "SELECT NULLIF(TRIM(pr_head_sha), '') FROM tasks WHERE id = ?1",
                    [work_item_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            if parent.pr_mergeable_state.as_deref() == Some("mergeable")
                && parent.ci_required_state.as_deref() == Some("success")
                && parent_head.as_deref() == Some(head)
            {
                pending.push(boss_event_bus::Event::MergeIntentReadyToSettle {
                    work_item_id: work_item_id.to_owned(),
                    pr_url: pr_url.to_owned(),
                    head_sha: Some(head.to_owned()),
                });
            }
        }
        crate::board_notifications::stage_task_board_change(&mut pending, &tx, work_item_id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        tracing::info!(
            work_item_id,
            pr_url,
            intent_id = %intent.id,
            head_sha = %head,
            skip_reason = skip_reason.unwrap_or("noop_skip"),
            "merge intent: trivial review-fix skip approved pushed head and continued merge request",
        );
        Ok(true)
    }

    /// Resolve the comparison baseline for `ReviewKind::ReviewFix`.
    ///
    /// Defaults to `intent.approved_head_sha`. When an accounted engine repair
    /// (conflict resolution or CI fix) moved the PR from `approved_head_sha` to
    /// an intermediate head `H_pre` that underwent a full AI review pass
    /// (`completed_with_findings`) before the earliest review-finding revision
    /// ran, returns `H_pre` so significance review judges the review-fix delta
    /// rather than rejecting the already-reviewed conflict/CI repair's files.
    pub fn merge_intent_review_fix_baseline(&self, intent: &MergeIntent) -> Result<Option<String>> {
        let Some(approved) = intent.approved_head_sha.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let conn = self.connect()?;
        if !review_fix_settlement_enabled_in(&conn)? {
            return Ok(Some(approved.to_owned()));
        }
        let pre_fix_head: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT COALESCE(
                         (SELECT NULLIF(TRIM(v.head_sha), '')
                          FROM pr_review_verdicts v
                          WHERE v.revision_task_id = t.id
                            AND v.gate_outcome = 'completed_with_findings'
                          ORDER BY v.created_at DESC LIMIT 1),
                         (SELECT NULLIF(TRIM(e.pr_head_before), '')
                          FROM work_executions e
                          WHERE e.work_item_id = t.id
                            AND e.kind = 'revision_implementation'
                            AND e.status = 'completed'
                          ORDER BY CAST(e.created_at AS INTEGER) ASC, e.id ASC LIMIT 1)
                     )
                     FROM tasks t
                     WHERE t.parent_task_id = ?1
                       AND t.kind = 'revision'
                       AND t.deleted_at IS NULL
                       AND t.archived_at IS NULL
                       AND t.created_via LIKE '{pr_review}%'
                       AND t.created_via NOT LIKE 'pr_review:scope%'
                       AND t.created_via NOT LIKE '{post_merge}%'
                       AND CAST(t.created_at AS INTEGER) >= CAST(?2 AS INTEGER)
                       AND t.id NOT IN (
                           SELECT cleared.value
                           FROM merge_intent_review_attempts a JOIN merge_intents mi ON mi.id = a.intent_id,
                                json_each(CASE WHEN json_valid(a.detail) THEN a.detail ELSE '{{}}' END, '$.cleared_revisions') cleared
                           WHERE mi.id = ?3 AND a.head_sha = mi.approved_head_sha AND a.error_class = 'delta_review_approved'
                       )
                     ORDER BY CAST(t.created_at AS INTEGER) ASC, t.id ASC
                     LIMIT 1",
                    pr_review = boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
                    post_merge = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
                ),
                params![intent.work_item_id, intent.requested_at, intent.id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(candidate_base) = pre_fix_head.filter(|h| h != approved)
            && merge_intent_repaired_head_in(&conn, intent, &candidate_base)?
            && matches!(
                crate::review_badge::gate_outcome_at_head(&conn, &intent.work_item_id, &candidate_base)?.as_deref(),
                Some(crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS)
            )
        {
            return Ok(Some(candidate_base));
        }
        Ok(Some(approved.to_owned()))
    }

    /// Remaining seconds until the next `claim_merge_repair_review` retry
    /// window opens for an active `waiting_for_review_fix` request on `head`.
    pub fn merge_intent_review_retry_delay_secs(&self, intent_id: &str, head: &str) -> Result<Option<u64>> {
        let head = head.trim();
        if head.is_empty() {
            return Ok(None);
        }
        let conn = self.connect()?;
        if !review_fix_settlement_enabled_in(&conn)? {
            return Ok(None);
        }
        let remaining: Option<i64> = conn
            .query_row(
                "SELECT (a.last_attempt + 60 * min(a.attempts, 15)) - unixepoch()
                 FROM merge_intent_review_attempts a
                 JOIN merge_intents mi ON mi.id = a.intent_id
                 WHERE a.intent_id = ?1
                   AND a.head_sha = ?2
                   AND mi.status = 'active'
                   AND mi.reason = ?3
                   AND (
                       (a.error_class = 'transient' AND a.attempts < 3)
                       OR a.error_class = 'main_snapshot'
                       OR (a.error_class IS NULL AND a.detail IS NULL AND a.attempts < 4)
                   )",
                params![
                    intent_id,
                    head,
                    boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
                ],
                |row| row.get(0),
            )
            .optional()?;
        Ok(remaining.filter(|secs| *secs > 0).map(|secs| secs as u64))
    }

    /// Whether a completed automatic pre-merge review-finding revision created
    /// since `intent.requested_at` recorded `head` as its pushed head
    /// (`work_executions.pr_head_after`).
    pub fn merge_intent_review_fix_head_accounted(&self, intent: &MergeIntent, head: &str) -> Result<bool> {
        merge_intent_review_fix_head_accounted_in(&*self.connect()?, intent, head)
    }

    /// Load finding file scope and summaries for all automatic pre-merge
    /// review-finding revisions created since `intent.requested_at`.
    ///
    /// Fails closed (returns empty `finding_files`) if any review-finding
    /// revision lacks identifiable finding file paths.
    pub fn merge_intent_review_fix_context(&self, intent: &MergeIntent) -> Result<MergeIntentReviewFixContext> {
        let conn = self.connect()?;
        let settlement_enabled = review_fix_settlement_enabled_in(&conn)?;
        let cleared_filter = if settlement_enabled {
            "AND t.id NOT IN (
                 SELECT cleared.value
                 FROM merge_intent_review_attempts a JOIN merge_intents mi ON mi.id = a.intent_id,
                      json_each(CASE WHEN json_valid(a.detail) THEN a.detail ELSE '{}' END, '$.cleared_revisions') cleared
                 WHERE mi.id = ?3 AND a.head_sha = mi.approved_head_sha AND a.error_class = 'delta_review_approved'
             )"
        } else {
            ""
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT t.id, t.name, t.created_via, t.description,
                    COALESCE(
                        (SELECT p.payload_json FROM pr_review_verdicts v
                         JOIN worker_proposals p ON p.id = v.proposal_id
                         WHERE v.revision_task_id = t.id
                         ORDER BY v.created_at DESC LIMIT 1),
                        (SELECT p.payload_json FROM worker_proposals p
                         WHERE p.id = substr(t.created_via, {prefix_len})
                           AND p.kind = 'review_verdict'
                         LIMIT 1)
                    ) AS payload_json,
                    COALESCE(
                        (SELECT v.proposal_id FROM pr_review_verdicts v
                         WHERE v.revision_task_id = t.id
                         ORDER BY v.created_at DESC LIMIT 1),
                        (SELECT p.id FROM worker_proposals p
                         WHERE p.id = substr(t.created_via, {prefix_len})
                           AND p.kind = 'review_verdict'
                         LIMIT 1)
                    ) AS proposal_id
             FROM tasks t
             WHERE {findings}
               {cleared_filter}
             ORDER BY CAST(t.created_at AS INTEGER) ASC, t.id ASC",
            prefix_len = boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX.len() + 1,
            findings = crate::merge_intent_repair_evidence::findings_revision_in_request(),
        ))?;
        let map_row = |row: &Row<'_>| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        };
        let rows: Vec<_> = if settlement_enabled {
            stmt.query_map(params![intent.work_item_id, intent.requested_at, intent.id], map_row)?
                .collect::<rusqlite::Result<_>>()?
        } else {
            stmt.query_map(params![intent.work_item_id, intent.requested_at], map_row)?
                .collect::<rusqlite::Result<_>>()?
        };

        let mut all_files = Vec::new();
        let mut all_summaries = Vec::new();
        let mut any_missing_files = false;

        for row in rows {
            let (_id, _name, _created_via, description, payload_json, proposal_id) = row;

            let mut rev_files = Vec::new();
            let mut rev_summaries = Vec::new();

            if let Some(raw_payload) = payload_json
                && let Ok(payload) = serde_json::from_str::<boss_protocol::ReviewVerdictProposalPayload>(&raw_payload)
                && let Ok(verdict) = serde_json::from_value::<boss_pr_review::SupervisorVerdict>(payload.verdict)
            {
                let scoped_ids: std::collections::HashSet<String> = proposal_id
                    .as_deref()
                    .and_then(|pid| {
                        let mut s = conn
                            .prepare("SELECT finding_id FROM pr_review_scope_decisions WHERE proposal_id = ?1")
                            .ok()?;
                        let ids = s
                            .query_map([pid], |r| r.get::<_, String>(0))
                            .ok()?
                            .filter_map(std::result::Result::ok)
                            .collect();
                        Some(ids)
                    })
                    .unwrap_or_default();
                for finding in verdict.findings {
                    if finding.id.as_deref().is_some_and(|fid| scoped_ids.contains(fid)) {
                        continue;
                    }
                    let file = finding.file.trim();
                    if !file.is_empty() {
                        rev_files.push(file.to_owned());
                    }
                    let title = finding.title.trim();
                    if !title.is_empty() {
                        rev_summaries.push(title.to_owned());
                    }
                }
            } else {
                let (parsed_files, parsed_titles) = parse_findings_from_description(&description);
                rev_files.extend(parsed_files);
                rev_summaries.extend(parsed_titles);
            }

            if rev_files.is_empty() {
                any_missing_files = true;
            }
            for file in rev_files {
                if !all_files.contains(&file) {
                    all_files.push(file);
                }
            }
            for summary in rev_summaries {
                if !all_summaries.contains(&summary) {
                    all_summaries.push(summary);
                }
            }
        }

        Ok(MergeIntentReviewFixContext {
            finding_files: if any_missing_files { Vec::new() } else { all_files },
            finding_summaries: all_summaries,
        })
    }

    /// A repair must name the current commit, not merely have run sometime
    /// since approval. Publication completion copies the confirmed commit onto
    /// an attempt even when the poller retired it before the revision finished.
    /// A repair revision that runs again after its attempt already holds an
    /// earlier commit records the later push on its own run, which
    /// `merge_intent_repair_evidence` reads.
    pub fn merge_intent_repaired_head(&self, intent: &MergeIntent, head: &str) -> Result<bool> {
        merge_intent_repaired_head_in(&*self.connect()?, intent, head)
    }

    /// Remember a semantic decision for this exact repaired head. A check wait
    /// or restart does not need another model call; every new head is compared
    /// against the original approval again, so small changes cannot accumulate.
    pub fn record_merge_intent_review(&self, intent_id: &str, head: &str, detail: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if intent_scope_hold_vetoes_approval_in(&tx, intent_id)? {
            return Ok(false);
        }
        let updated = tx.execute(
            "UPDATE merge_intents SET automatic_merges = CASE WHEN decided_head_sha = ?2
                THEN automatic_merges ELSE 0 END, decided_head_sha = ?2, reason = NULL,
                detail = CASE WHEN detail LIKE ?4 || '%' THEN detail ELSE ?3 END
             WHERE id = ?1 AND status = 'active'",
            params![
                intent_id,
                head,
                format!("Merge requested: {detail}"),
                crate::merge_freshness::MERGE_FRESHNESS_UPDATED_PREFIX
            ],
        )?;
        tx.commit()?;
        Ok(updated > 0)
    }

    /// True when an unanswered scope decision currently forbids approving a new
    /// head for `work_item_id` (and the `merge_intent_scope_hold_veto` flag is on).
    pub fn merge_intent_scope_hold_vetoes_approval(&self, work_item_id: &str) -> Result<bool> {
        scope_hold_vetoes_approval_in(&*self.connect()?, work_item_id)
    }

    /// All revision insertions advance this generation, including subsequently
    /// archived/deleted revisions, so one revision cannot replace another in
    /// an in-flight significance assessment.
    pub fn merge_intent_revision_generation(&self, parent_id: &str) -> Result<usize> {
        Ok(self.connect()?.query_row(
            "SELECT COUNT(*) FROM tasks WHERE parent_task_id = ?1 AND kind = 'revision'",
            [parent_id],
            |row| row.get(0),
        )?)
    }

    /// Record that a held human merge request passed minor-change significance
    /// review after an automatic PR review-finding revision and is continuing
    /// on `head`, recording the one-line summary on the card.
    pub fn record_merge_intent_review_fix_continued(
        &self,
        intent_id: &str,
        head: &str,
        summary: &str,
        revision_count: usize,
    ) -> Result<bool> {
        let cleaned = summary.trim().replace(['\n', '\r'], " ");
        let detail = format!("{}{cleaned}", boss_protocol::MERGE_INTENT_CONTINUED_REVIEW_FIX_PREFIX);
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if intent_scope_hold_vetoes_approval_in(&tx, intent_id)? {
            return Ok(false);
        }
        let updated = tx.execute(
            "UPDATE merge_intents SET automatic_merges = CASE WHEN decided_head_sha = ?2
                THEN automatic_merges ELSE 0 END, decided_head_sha = ?2, reason = NULL, detail = ?3
             WHERE id = ?1 AND status = 'active'
               AND (SELECT COUNT(*) FROM tasks t
                    WHERE t.parent_task_id = merge_intents.work_item_id AND t.kind = 'revision') = ?4",
            params![intent_id, head, detail, revision_count],
        )?;
        tx.commit()?;
        Ok(updated > 0)
    }

    /// Hold `intent_id` in `reason = 'awaiting_delta_review'` while the normal
    /// AI reviewer pair reviews the delta introduced by an automatic repair at
    /// `head` (instead of raising an owner confirmation question).
    pub fn hold_merge_intent_for_delta_review(&self, intent_id: &str, head: &str) -> Result<bool> {
        let head = head.trim();
        if head.is_empty() {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let Some(work_item_id): Option<String> = tx
            .query_row(
                "SELECT work_item_id FROM merge_intents WHERE id = ?1 AND status = 'active'",
                [intent_id],
                |row| row.get(0),
            )
            .optional()?
        else {
            return Ok(false);
        };
        let updated = tx.execute(
            "UPDATE merge_intents
             SET reason = ?2,
                 detail = ?3,
                 decided_head_sha = ?4,
                 fix_owed_since = NULL
             WHERE id = ?1 AND status = 'active'",
            params![
                intent_id,
                boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
                DELTA_REVIEW_IN_PROGRESS_DETAIL,
                head,
            ],
        )?;
        if updated == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt, error_class, detail)
             VALUES (?1, ?2, 0, unixepoch(), ?3, '')
             ON CONFLICT(intent_id, head_sha) DO UPDATE
             SET attempts = CASE WHEN error_class IN (?3, 'delta_dispatch_error') THEN attempts ELSE 0 END,
                 last_attempt = CASE WHEN error_class IN (?3, 'delta_dispatch_error') THEN last_attempt ELSE unixepoch() END,
                 error_class = CASE WHEN error_class = 'delta_dispatch_error' THEN error_class ELSE ?3 END,
                 detail = CASE WHEN error_class = ?3 THEN detail ELSE '' END",
            params![intent_id, head, DELTA_REVIEW_ERROR_CLASS],
        )?;
        crate::board_notifications::stage_task_board_change(&mut pending, &tx, &work_item_id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(true)
    }

    /// Real dispatch failures and failed batches are durable and backed off.
    /// Admission deferrals, the first hold (`attempts = 0`), and a significance
    /// claim that has not yet recorded a batch (`detail` empty) spend no delay.
    /// Failed batches are always paced; batch exhaustion is reported by the
    /// failed-status caller, never silently capped here.
    pub fn merge_intent_delta_dispatch_due(&self, intent_id: &str, head: &str) -> Result<bool> {
        Ok(self.connect()?.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM merge_intent_review_attempts
             WHERE intent_id = ?1 AND head_sha = ?2
               AND ((error_class = 'delta_dispatch_error'
                     AND (attempts >= 3 OR last_attempt > unixepoch() - 60 * attempts))
                 OR (error_class = 'awaiting_delta_review'
                     AND attempts > 0 AND NULLIF(detail, '') IS NOT NULL
                     AND last_attempt > unixepoch() - 60 * attempts)))",
            params![intent_id, head],
            |row| row.get(0),
        )?)
    }

    pub fn record_merge_intent_delta_dispatch_error(&self, intent_id: &str, head: &str, detail: &str) -> Result<i64> {
        Ok(self.connect()?.query_row(
            "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt, error_class, detail)
             VALUES (?1, ?2, 1, unixepoch(), 'delta_dispatch_error', ?3)
             ON CONFLICT(intent_id, head_sha) DO UPDATE
             SET attempts = attempts + 1, last_attempt = unixepoch(), error_class = 'delta_dispatch_error', detail = ?3
             RETURNING attempts",
            params![intent_id, head, detail],
            |row| row.get(0),
        )?)
    }

    /// Report infrastructure exhaustion without turning it into permission to merge unchecked code.
    pub fn report_merge_intent_delta_review_failure(&self, intent_id: &str, detail: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        if let Some(intent) = crate::merge_intent::query_intent(&tx, "id = ?1 AND status = 'active'", [intent_id])? {
            if intent.detail.as_deref() == Some(detail) {
                return Ok(());
            }
            tx.execute(
                "UPDATE merge_intents SET detail = ?2 WHERE id = ?1",
                params![intent_id, detail],
            )?;
            crate::workitems::upsert_refreshing_work_item_attention_in_tx(
                &tx,
                &intent.work_item_id,
                boss_engine_storage_values::attention_kinds::PR_REVIEW_QUORUM_FAILED_ATTENTION_KIND,
                "Automatic repair review could not complete",
                detail,
            )?;
            crate::board_notifications::stage_task_board_change(&mut pending, &tx, &intent.work_item_id)?;
        }
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }

    /// Record the pre-merge review batch id dispatched for an active
    /// `awaiting_delta_review` merge intent at `head`.
    pub fn record_merge_intent_delta_review_batch(&self, intent_id: &str, head: &str, batch_id: &str) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt, error_class, detail)
             VALUES (?1, ?2, 1, unixepoch(), ?3, ?4)
             ON CONFLICT(intent_id, head_sha) DO UPDATE
             SET attempts = CASE
                     WHEN error_class = ?3 AND detail = ?4 THEN attempts
                     WHEN error_class IN (?3, 'delta_dispatch_error') THEN attempts + 1
                     ELSE 1
                 END,
                 last_attempt = unixepoch(),
                 error_class = ?3,
                 detail = ?4",
            params![intent_id, head, DELTA_REVIEW_ERROR_CLASS, batch_id],
        )?;
        Ok(())
    }

    /// Inspect the current state of the delta AI review batch for `(intent, head)`.
    pub fn merge_intent_delta_review_status(
        &self,
        intent: &MergeIntent,
        head: &str,
    ) -> Result<MergeIntentDeltaReviewStatus> {
        let conn = self.connect()?;
        let live_batch_id: Option<String> = conn
            .query_row(
                "SELECT id FROM pr_review_batches
                 WHERE cycle_root_id = ?1
                   AND phase = 'pre_merge'
                   AND target_sha = ?2
                   AND status IN ('collecting', 'supervising', 'applying')
                 ORDER BY generation DESC, created_at DESC LIMIT 1",
                params![intent.work_item_id, head],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(batch_id) = live_batch_id {
            return Ok(MergeIntentDeltaReviewStatus::InFlight { batch_id });
        }

        let attempt: Option<(i64, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT attempts, error_class, detail FROM merge_intent_review_attempts
                 WHERE intent_id = ?1 AND head_sha = ?2",
                params![intent.id, head],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((attempts, error_class, detail)) = attempt else {
            return Ok(MergeIntentDeltaReviewStatus::NotDispatched);
        };
        if error_class.as_deref() != Some(DELTA_REVIEW_ERROR_CLASS) {
            return Ok(MergeIntentDeltaReviewStatus::NotDispatched);
        }
        let Some(batch_id) = detail.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) else {
            return Ok(MergeIntentDeltaReviewStatus::NotDispatched);
        };

        let batch_status: Option<String> = conn
            .query_row(
                "SELECT status FROM pr_review_batches WHERE id = ?1",
                [&batch_id],
                |row| row.get(0),
            )
            .optional()?;
        match batch_status.as_deref() {
            Some("collecting" | "supervising" | "applying") => Ok(MergeIntentDeltaReviewStatus::InFlight { batch_id }),
            Some("completed") => {
                let gate_outcome: Option<String> = conn
                    .query_row(
                        "SELECT gate_outcome FROM pr_review_verdicts WHERE batch_id = ?1 ORDER BY created_at DESC LIMIT 1",
                        [&batch_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                match gate_outcome.as_deref() {
                    Some(crate::review_verdicts::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN) => {
                        Ok(MergeIntentDeltaReviewStatus::CompletedClean { batch_id })
                    }
                    Some(crate::review_verdicts::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS) => {
                        Ok(MergeIntentDeltaReviewStatus::CompletedWithFindings { batch_id })
                    }
                    Some(crate::review_verdicts::REVIEW_GATE_OUTCOME_STALE_HEAD) => {
                        Ok(MergeIntentDeltaReviewStatus::NotDispatched)
                    }
                    _ => Ok(MergeIntentDeltaReviewStatus::Failed { batch_id, attempts }),
                }
            }
            Some("failed") => Ok(MergeIntentDeltaReviewStatus::Failed { batch_id, attempts }),
            _ => Ok(MergeIntentDeltaReviewStatus::NotDispatched),
        }
    }

    /// Classify a `completed_with_findings` delta review: still waiting on a
    /// revision or scope question, stalled with unresolved findings, or fully
    /// dispositioned as not blocking.
    pub fn merge_intent_delta_findings_wait(&self, intent: &MergeIntent) -> Result<MergeIntentDeltaFindingsWait> {
        let conn = self.connect()?;
        let open_revision: bool = conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM tasks
                 WHERE parent_task_id = ?1
                   AND kind = 'revision'
                   AND deleted_at IS NULL
                   AND archived_at IS NULL
                   AND status IN ('todo', 'active')
                   AND created_via LIKE '{pr_review}%'
                   AND created_via NOT LIKE 'pr_review:scope%'
                   AND created_via NOT LIKE '{post_merge}%')",
                pr_review = boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
                post_merge = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
            ),
            [&intent.work_item_id],
            |row| row.get(0),
        )?;
        let unanswered_scope = has_unanswered_scope_hold_in(&conn, &intent.work_item_id)?;
        if open_revision || unanswered_scope {
            return Ok(MergeIntentDeltaFindingsWait::Waiting);
        }
        let remaining_revision: bool = conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM tasks
                 WHERE parent_task_id = ?1
                   AND kind = 'revision'
                   AND deleted_at IS NULL
                   AND archived_at IS NULL
                   AND status != 'archived'
                   AND created_via LIKE '{pr_review}%'
                   AND created_via NOT LIKE 'pr_review:scope%'
                   AND created_via NOT LIKE '{post_merge}%')",
                pr_review = boss_protocol::CREATED_VIA_PR_REVIEW_PREFIX,
                post_merge = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
            ),
            [&intent.work_item_id],
            |row| row.get(0),
        )?;
        if remaining_revision {
            Ok(MergeIntentDeltaFindingsWait::Unresolved)
        } else {
            Ok(MergeIntentDeltaFindingsWait::AllNonBlocking)
        }
    }

    /// Re-approve `head` on an active `awaiting_delta_review` merge intent once
    /// the AI review on `head` completes cleanly.
    pub fn approve_merge_intent_after_delta_review(&self, intent_id: &str, head: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let Some((work_item_id, pr_url)): Option<(String, String)> = tx
            .query_row(
                "SELECT work_item_id, pr_url FROM merge_intents
                 WHERE id = ?1 AND status = 'active' AND reason = ?2",
                params![intent_id, boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
        else {
            return Ok(false);
        };
        let approved = approve_merge_intent_after_delta_review_in_tx(&tx, &mut pending, &work_item_id, &pr_url, head)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(approved)
    }

    /// Return the originally approved head SHA when `cycle_root_id` has an
    /// active merge request awaiting delta AI review on `target_sha`, so
    /// reviewer spawning focuses the normal reviewer pair on the delta since
    /// `approved_head_sha`.
    pub fn active_delta_review_approved_head(&self, cycle_root_id: &str, target_sha: &str) -> Result<Option<String>> {
        let target = target_sha.trim();
        if target.is_empty() {
            return Ok(None);
        }
        let approved: Option<String> = self
            .query_opt(
                "SELECT NULLIF(TRIM(approved_head_sha), '') FROM merge_intents
                 WHERE work_item_id = ?1
                   AND status = 'active'
                   AND reason = ?2
                   AND decided_head_sha = ?3",
                params![
                    cycle_root_id,
                    boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
                    target,
                ],
                |row| row.get(0),
            )?
            .flatten();
        Ok(approved.filter(|sha| sha != target))
    }

    /// Return the active standing merge request's remediation review scope when
    /// `cycle_root_id` has an active non-automatic merge intent at `pr_url`
    /// whose `approved_head_sha` differs from `target_sha` and `target_sha` was
    /// produced by an automatic merge-flow remediation (conflict resolution,
    /// rebase, CI fix, or an explicit `awaiting_delta_review` hold).
    pub fn active_merge_remediation_review_scope(
        &self,
        cycle_root_id: &str,
        pr_url: &str,
        target_sha: &str,
        producing_work_item_id: Option<&str>,
    ) -> Result<Option<ActiveMergeRemediationReviewScope>> {
        active_merge_remediation_review_scope_in(
            &*self.connect()?,
            cycle_root_id,
            pr_url,
            target_sha,
            producing_work_item_id,
        )
    }

    /// True when a `pre_merge` review batch created at or after
    /// `intent.requested_at` already completed cleanly (`completed_clean`) on
    /// `head` with no open in-PR revision.
    pub fn merge_intent_has_clean_post_request_review_batch(&self, intent: &MergeIntent, head: &str) -> Result<bool> {
        let head = head.trim();
        if head.is_empty() {
            return Ok(false);
        }
        let conn = self.connect()?;
        let live_writer = crate::live_chain_writer_sql("t");
        let has_open_revision: bool = conn.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM tasks t
                 WHERE t.parent_task_id = ?1
                   AND t.kind = 'revision'
                   AND t.deleted_at IS NULL
                   AND t.archived_at IS NULL
                   AND {live_writer})"
            ),
            [&intent.work_item_id],
            |row| row.get(0),
        )?;
        if has_open_revision || scope_hold_vetoes_approval_in(&conn, &intent.work_item_id)? {
            return Ok(false);
        }
        Ok(conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM pr_review_batches b
                JOIN pr_review_verdicts v ON v.batch_id = b.id
                WHERE b.cycle_root_id = ?1
                  AND b.pr_url = ?2
                  AND b.phase = 'pre_merge'
                  AND b.target_sha = ?3
                  AND b.status = 'completed'
                  AND CAST(b.created_at AS INTEGER) >= CAST(?4 AS INTEGER)
                  AND v.gate_outcome = ?5
            )",
            params![
                intent.work_item_id,
                intent.pr_url,
                head,
                intent.requested_at,
                crate::review_verdicts::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            ],
            |row| row.get(0),
        )?)
    }

    /// Record that `head` already passed a post-request pre-merge AI review
    /// batch so merge-intent continuation proceeds without reminting a second
    /// review batch on the same commit.
    pub fn record_merge_intent_remediation_batch_approved(&self, intent_id: &str, head: &str) -> Result<bool> {
        let head = head.trim();
        if head.is_empty() {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = PendingEvents::new();
        let Some(work_item_id): Option<String> = tx
            .query_row(
                "SELECT work_item_id FROM merge_intents WHERE id = ?1 AND status = 'active'",
                [intent_id],
                |row| row.get(0),
            )
            .optional()?
        else {
            return Ok(false);
        };
        if scope_hold_vetoes_approval_in(&tx, &work_item_id)? {
            return Ok(false);
        }
        let updated = tx.execute(
            "UPDATE merge_intents
             SET approved_head_sha = ?2,
                 decided_head_sha = ?2,
                 reason = NULL,
                 detail = 'Merge requested: automatic fix passed AI review',
                 fix_owed_since = NULL,
                 automatic_merges = CASE WHEN decided_head_sha = ?2 THEN automatic_merges ELSE 0 END
             WHERE id = ?1 AND status = 'active'",
            params![intent_id, head],
        )?;
        if updated == 0 {
            return Ok(false);
        }
        crate::board_notifications::stage_task_board_change(&mut pending, &tx, &work_item_id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(true)
    }

    /// Load explicit owner decisions recorded on `work_item_id` (answered
    /// operator questions and answered scope-gate decisions) so repair review
    /// can detect if an automatic fix reverses an explicit owner call.
    pub fn recorded_owner_decisions_for_work_item(&self, work_item_id: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut decisions = Vec::new();
        if crate::schema_init::table_exists(&conn, "operator_questions")? {
            let mut stmt = conn.prepare(
                "SELECT question_json, answer_json FROM operator_questions
                 WHERE work_item_id = ?1
                   AND status = 'answered'
                   AND proposal_id != 'merge_intent_decision'
                   AND answer_json IS NOT NULL
                 ORDER BY created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([work_item_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (q_json, a_json) = row?;
                let q_text = serde_json::from_str::<boss_protocol::OperatorQuestion>(&q_json)
                    .map(|q| q.text)
                    .unwrap_or(q_json);
                let answer = serde_json::from_str::<serde_json::Value>(&a_json)
                    .ok()
                    .and_then(|v| {
                        v.get("answer")
                            .or_else(|| v.get("choice"))
                            .and_then(|inner| inner.as_str())
                            .map(str::to_owned)
                            .or_else(|| v.as_str().map(str::to_owned))
                    })
                    .unwrap_or(a_json);
                if !q_text.trim().is_empty() && !answer.trim().is_empty() {
                    decisions.push(format!(
                        "Question: {} -> Owner answered: {}",
                        q_text.trim(),
                        answer.trim()
                    ));
                }
            }
        }
        if crate::schema_init::table_exists(&conn, "pr_review_scope_decisions")? {
            let mut stmt = conn.prepare(
                "SELECT finding_file, finding_title, answer FROM pr_review_scope_decisions
                 WHERE work_item_id = ?1 AND answer != 'unanswered'
                 ORDER BY raised_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([work_item_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (file, title, answer) = row?;
                if !title.trim().is_empty() {
                    decisions.push(format!(
                        "Review scope decision ({}) on `{}`: {}",
                        answer.trim(),
                        file.trim(),
                        title.trim()
                    ));
                }
            }
        }
        Ok(decisions)
    }
}

/// [`has_unanswered_scope_hold_in`] as a veto on approving a new head, behind
/// the `merge_intent_scope_hold_veto` kill switch. Absent metadata means on.
fn scope_hold_vetoes_approval_in(conn: &rusqlite::Connection, work_item_id: &str) -> Result<bool> {
    let enabled: bool = conn.query_row(
        "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = ?1), 1)",
        [boss_feature_flags::MERGE_INTENT_SCOPE_HOLD_VETO_FLAG],
        |row| row.get(0),
    )?;
    Ok(enabled && has_unanswered_scope_hold_in(conn, work_item_id)?)
}

fn intent_scope_hold_vetoes_approval_in(conn: &rusqlite::Connection, intent_id: &str) -> Result<bool> {
    let work_item_id: Option<String> = conn
        .query_row(
            "SELECT work_item_id FROM merge_intents WHERE id = ?1",
            [intent_id],
            |row| row.get(0),
        )
        .optional()?;
    match work_item_id {
        Some(work_item_id) => scope_hold_vetoes_approval_in(conn, &work_item_id),
        None => Ok(false),
    }
}

fn has_unanswered_scope_hold_in(conn: &rusqlite::Connection, work_item_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pr_review_scope_decisions
             WHERE work_item_id = ?1 AND answer = 'unanswered' AND holds_merge_intent = 1)
         OR EXISTS(SELECT 1 FROM tasks
             WHERE parent_task_id = ?1
               AND created_via LIKE 'pr_review:scope:%'
               AND deleted_at IS NULL
               AND archived_at IS NULL
               AND status = 'blocked'
               AND blocked_reason = 'awaiting_operator_answer')",
        [work_item_id],
        |row| row.get(0),
    )?)
}

/// Re-approve `head` on an active `awaiting_delta_review` merge intent inside
/// an existing write transaction (used both by `commit_applied_review_verdict`
/// when a clean pre-merge review verdict commits and by
/// `settle_with_remediation_options` as a safety net).
pub(crate) fn approve_merge_intent_after_delta_review_in_tx(
    tx: &rusqlite::Transaction<'_>,
    pending: &mut PendingEvents,
    work_item_id: &str,
    pr_url: &str,
    head: &str,
) -> Result<bool> {
    let head = head.trim();
    if head.is_empty() {
        return Ok(false);
    }
    let Some(intent_id): Option<String> = tx
        .query_row(
            "SELECT id FROM merge_intents
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active' AND reason = ?3",
            params![
                work_item_id,
                pr_url,
                boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW
            ],
            |row| row.get(0),
        )
        .optional()?
    else {
        return Ok(false);
    };
    let intent = crate::merge_intent::query_intent(tx, "id = ?1", [&intent_id])?
        .expect("active intent selected in this transaction");
    let findings_head = merge_intent_review_fix_head_accounted_in(tx, &intent, head)?;
    let repair_head = merge_intent_repaired_head_in(tx, &intent, head)?;
    // A new repair must first pass the scope/owner-decision comparison.
    // Completed findings revisions are already scoped by their originating verdict.
    if !(findings_head || (repair_head && intent.decided_head_sha.as_deref() == Some(head))) {
        return Ok(false);
    }
    let has_open_revision: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks
         WHERE parent_task_id = ?1
           AND kind = 'revision'
           AND deleted_at IS NULL
           AND archived_at IS NULL
           AND status IN ('todo', 'active'))",
        [work_item_id],
        |row| row.get(0),
    )?;
    if has_open_revision || scope_hold_vetoes_approval_in(tx, work_item_id)? {
        return Ok(false);
    }
    let updated = tx.execute(
        "UPDATE merge_intents
         SET approved_head_sha = ?2,
             decided_head_sha = ?2,
             reason = NULL,
             detail = 'Merge requested: automatic fix passed AI review',
             fix_owed_since = NULL,
             automatic_merges = 0,
             head_bounce = NULL
         WHERE id = ?1 AND status = 'active' AND reason = ?3",
        params![
            intent_id,
            head,
            boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW
        ],
    )?;
    if updated == 0 {
        return Ok(false);
    }
    tx.execute(
        "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt, error_class, detail)
         VALUES (?1, ?2, 1, unixepoch(), ?3, json_object('cleared_revisions', json((SELECT json_group_array(id) FROM tasks WHERE parent_task_id = ?4 AND kind = 'revision'))))
         ON CONFLICT(intent_id, head_sha) DO UPDATE
         SET error_class = ?3, detail = excluded.detail, last_attempt = unixepoch()",
        params![intent_id, head, DELTA_REVIEW_APPROVED_ERROR_CLASS, work_item_id],
    )?;
    if let Some(parent) = query_task(tx, work_item_id)?.filter(|t| t.deleted_at.is_none() && !t.status.is_terminal()) {
        let _ = crate::merge_intent_decision::try_resubmit_trunk_on_approval(tx, &parent, pr_url)?;
    }
    crate::board_notifications::stage_task_board_change(pending, tx, work_item_id)?;
    Ok(true)
}

pub(crate) fn merge_intent_review_fix_head_accounted_in(
    conn: &Connection,
    intent: &MergeIntent,
    head: &str,
) -> Result<bool> {
    let mut visiting = std::collections::HashSet::from([head.trim().to_owned()]);
    review_fix_head_connected_in(conn, intent, head, &mut visiting)
}

pub(crate) fn review_fix_head_connected_in(
    conn: &Connection,
    intent: &MergeIntent,
    head: &str,
    visiting: &mut std::collections::HashSet<String>,
) -> Result<bool> {
    let head = head.trim();
    if head.is_empty() {
        return Ok(false);
    }
    let completed: bool = conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM tasks t
                 JOIN work_executions e ON e.work_item_id = t.id
                 WHERE {findings}
                   AND e.kind = 'revision_implementation'
                   AND e.status = 'completed'
                   AND NOT EXISTS (SELECT 1 FROM merge_intents mi WHERE mi.id = ?4
                       AND mi.last_dequeue_at IS NOT NULL
                       AND (e.finished_at IS NULL OR CAST(e.finished_at AS INTEGER) < mi.last_dequeue_at))
                   AND NULLIF(TRIM(e.pr_head_after), '') = ?3)",
            findings = crate::merge_intent_repair_evidence::findings_revision_in_request(),
        ),
        params![intent.work_item_id, intent.requested_at, head, intent.id],
        |row| row.get::<_, bool>(0),
    )?;
    if completed {
        return Ok(true);
    }
    if !crate::flags::merge_intent_failed_repair_push_evidence_enabled(conn)? {
        return Ok(false);
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT NULLIF(TRIM(p.head_before), '')
           FROM tasks t
           JOIN work_executions e ON e.work_item_id = t.id
           JOIN execution_verified_pushes p ON p.execution_id = e.id
          WHERE {findings}
            AND e.kind = 'revision_implementation'
            AND e.status NOT IN ('queued', 'ready', 'waiting_dependency', 'claimed', 'running', 'waiting_human')
            AND p.pr_url = ?5
            AND p.start_replaced = 0
            AND p.recorded_at >= CAST(?2 AS INTEGER)
            AND NOT EXISTS (SELECT 1 FROM merge_intents mi WHERE mi.id = ?4
                AND mi.last_dequeue_at IS NOT NULL
                AND p.recorded_at < mi.last_dequeue_at)
            AND TRIM(p.head_after) = ?3",
        findings = crate::merge_intent_repair_evidence::findings_revision_in_request(),
    ))?;
    let starts: Vec<Option<String>> = stmt
        .query_map(
            params![intent.work_item_id, intent.requested_at, head, intent.id, intent.pr_url],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    for start in starts.into_iter().flatten() {
        if start != head && crate::merge_intent_repair_evidence::connected(conn, intent, &start, visiting)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn merge_intent_repaired_head_in(conn: &Connection, intent: &MergeIntent, head: &str) -> Result<bool> {
    Ok(
        crate::merge_intent_repair_evidence::run_pushed_head(conn, intent, head)?
            || attempt_recorded_head(conn, intent, head)?,
    )
}

pub(crate) fn attempt_recorded_head(conn: &Connection, intent: &MergeIntent, head: &str) -> Result<bool> {
    let mut repaired = crate::merge_freshness::update_produced_head_in(conn, intent, head)?;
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

pub(crate) fn active_merge_remediation_review_scope_in(
    conn: &Connection,
    cycle_root_id: &str,
    pr_url: &str,
    target_sha: &str,
    producing_work_item_id: Option<&str>,
) -> Result<Option<ActiveMergeRemediationReviewScope>> {
    let target = target_sha.trim();
    if target.is_empty() {
        return Ok(None);
    }
    let Some((intent, origin)): Option<(MergeIntent, String)> = conn
        .query_row(
            "SELECT id, origin FROM merge_intents
             WHERE work_item_id = ?1 AND pr_url = ?2 AND status = 'active'",
            params![cycle_root_id, pr_url],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        .and_then(|(id, origin)| {
            crate::merge_intent::query_intent(conn, "id = ?1", [&id])
                .transpose()
                .map(|res| res.map(|intent| (intent, origin)))
        })
        .transpose()?
    else {
        return Ok(None);
    };
    if origin == crate::merge_intent::MERGE_INTENT_ORIGIN_AUTOMATIC {
        return Ok(None);
    }
    let Some(approved) = intent
        .approved_head_sha
        .as_deref()
        .map(str::trim)
        .filter(|sha| !sha.is_empty() && *sha != target)
        .map(str::to_owned)
    else {
        return Ok(None);
    };

    let explicit_delta_hold = intent.reason.as_deref()
        == Some(boss_protocol::MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
        && intent.decided_head_sha.as_deref().map(str::trim) == Some(target);
    let terminal_repaired = merge_intent_repaired_head_in(conn, &intent, target)?;
    if explicit_delta_hold || terminal_repaired {
        return Ok(Some(ActiveMergeRemediationReviewScope {
            intent_id: intent.id,
            approved_head_sha: approved,
            target_sha: target.to_owned(),
        }));
    }

    let producer = producing_work_item_id.map(str::trim).filter(|s| !s.is_empty());

    let verified_push_clause = if crate::flags::merge_intent_failed_repair_push_evidence_enabled(conn)? {
        "OR EXISTS(SELECT 1 FROM execution_verified_pushes p
                   WHERE p.execution_id = e.id
                     AND p.pr_url = ?2
                     AND TRIM(p.head_after) = ?5)"
    } else {
        ""
    };
    let conflict_accounted: bool = conn.query_row(
        &format!(
            "SELECT EXISTS(
                SELECT 1 FROM conflict_resolutions a
                WHERE a.work_item_id = ?1 AND a.pr_url = ?2
                  AND a.status NOT IN ('deferred', 'predicted')
                  AND (CAST(a.created_at AS INTEGER) >= CAST(?3 AS INTEGER)
                       OR NULLIF(TRIM(a.head_sha_before), '') = ?4)
                  AND ((a.status != 'failed' AND NULLIF(TRIM(a.head_sha_after), '') = ?5)
                       OR (NULLIF(TRIM(a.revision_task_id), '') IS NOT NULL
                           AND ((a.status != 'failed' AND a.revision_task_id = COALESCE(?6, ''))
                                OR EXISTS(SELECT 1 FROM work_executions e
                                          WHERE e.work_item_id = a.revision_task_id
                                            AND ((a.status != 'failed' AND NULLIF(TRIM(e.pr_head_after), '') = ?5)
                                                 {verified_push_clause})))))
            )"
        ),
        params![cycle_root_id, pr_url, intent.requested_at, approved, target, producer,],
        |row| row.get(0),
    )?;

    let ci_accounted: bool = !conflict_accounted
        && conn.query_row(
            &format!(
                "SELECT EXISTS(
                    SELECT 1 FROM ci_remediations a
                    WHERE a.work_item_id = ?1 AND a.pr_url = ?2
                      AND (CAST(a.created_at AS INTEGER) >= CAST(?3 AS INTEGER)
                           OR NULLIF(TRIM(a.before_commit_sha), '') = ?4
                           OR NULLIF(TRIM(a.head_sha_at_trigger), '') = ?4)
                      AND ((a.status != 'failed' AND NULLIF(TRIM(a.head_sha_after), '') = ?5)
                           OR (NULLIF(TRIM(a.revision_task_id), '') IS NOT NULL
                               AND ((a.status != 'failed' AND a.revision_task_id = COALESCE(?6, ''))
                                    OR EXISTS(SELECT 1 FROM work_executions e
                                              WHERE e.work_item_id = a.revision_task_id
                                                AND ((a.status != 'failed' AND NULLIF(TRIM(e.pr_head_after), '') = ?5)
                                                     {verified_push_clause})))))
                )"
            ),
            params![cycle_root_id, pr_url, intent.requested_at, approved, target, producer,],
            |row| row.get(0),
        )?;

    let revision_verified_clause = if crate::flags::merge_intent_failed_repair_push_evidence_enabled(conn)? {
        "OR EXISTS(SELECT 1 FROM execution_verified_pushes p
                   WHERE p.execution_id = e.id
                     AND p.pr_url = ?6
                     AND TRIM(p.head_after) = ?4)"
    } else {
        "OR (?6 IS NULL AND 0)"
    };
    let revision_accounted: bool = !conflict_accounted
        && !ci_accounted
        && conn.query_row(
            &format!(
                "SELECT EXISTS(
                    SELECT 1 FROM tasks t
                    WHERE t.parent_task_id = ?1
                      AND t.kind = 'revision'
                      AND t.deleted_at IS NULL
                      AND (t.created_via LIKE '{conflict}%' OR t.created_via LIKE '{ci}%')
                      AND (CAST(t.created_at AS INTEGER) >= CAST(?2 AS INTEGER)
                           OR EXISTS(SELECT 1 FROM work_executions e0
                                     WHERE e0.work_item_id = t.id
                                       AND NULLIF(TRIM(e0.pr_head_before), '') = ?3))
                      AND (t.id = COALESCE(?5, '')
                           OR EXISTS(SELECT 1 FROM work_executions e
                                     WHERE e.work_item_id = t.id
                                       AND (NULLIF(TRIM(e.pr_head_after), '') = ?4
                                            {revision_verified_clause})))
                )",
                conflict = boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX,
                ci = boss_protocol::CREATED_VIA_CI_FIX_PREFIX,
            ),
            params![cycle_root_id, intent.requested_at, approved, target, producer, pr_url],
            |row| row.get(0),
        )?;

    if conflict_accounted || ci_accounted || revision_accounted {
        Ok(Some(ActiveMergeRemediationReviewScope {
            intent_id: intent.id,
            approved_head_sha: approved,
            target_sha: target.to_owned(),
        }))
    } else {
        Ok(None)
    }
}
