//! Persistence for the narrow broken-main test-fix exception to the
//! out-of-scope automatic-repair rule.
//!
//! Each record is keyed by `(intent_id, head_sha)` so an exception approved for
//! one repair never carries over to a subsequent repair. A second repair on the
//! same merge request is always evaluated afresh.

use anyhow::Result;
use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;
use boss_protocol::{
    MERGE_INTENT_CONTINUED_BROKEN_MAIN_TEST_PREFIX, MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
    MERGE_INTENT_REVIEWING_BROKEN_MAIN_TEST_PREFIX, MergeIntent, MergeRepairComparison, MergeRequestEndReason,
    MergeRequestEnded,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::*;

pub const MIGRATION_ID: &str = "20270102_0050_merge_intent_broken_main_exceptions";

pub fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS merge_intent_broken_main_exceptions (
            intent_id               TEXT NOT NULL REFERENCES merge_intents(id) ON DELETE CASCADE,
            head_sha                TEXT NOT NULL,
            approved_head_sha       TEXT NOT NULL,
            out_of_scope_files_json TEXT NOT NULL,
            tests_json              TEXT NOT NULL,
            evidence_json           TEXT NOT NULL,
            comparison_json         TEXT,
            status                  TEXT NOT NULL CHECK (status IN ('awaiting_review', 'approved', 'rejected')),
            rejection_reason        TEXT,
            created_at              INTEGER NOT NULL DEFAULT (unixepoch()),
            decided_at              INTEGER,
            PRIMARY KEY (intent_id, head_sha)
        );",
    )?;
    Ok(())
}

/// Where engine-owned broken-main evidence came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrokenMainEvidenceSource {
    MainBuild,
    OtherPr,
}

/// One engine-verified citation proving a specific test target failed on
/// `main` or on another PR close in time to the repair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct BrokenMainEvidence {
    pub target: String,
    pub source: BrokenMainEvidenceSource,
    pub check_name: Option<String>,
    pub url: Option<String>,
    pub commit_sha: Option<String>,
    pub summary: String,
}

impl BrokenMainEvidence {
    pub fn display_citation(&self) -> String {
        self.summary.clone()
    }
}

/// Stored exception record for one `(intent_id, head_sha)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct BrokenMainTestException {
    pub intent_id: String,
    pub head_sha: String,
    pub approved_head_sha: String,
    pub out_of_scope_files: Vec<String>,
    pub tests: Vec<String>,
    pub evidence: Vec<BrokenMainEvidence>,
    pub comparison: Option<MergeRepairComparison>,
    pub status: String,
    pub rejection_reason: Option<String>,
    pub created_at: i64,
    pub decided_at: Option<i64>,
}

/// Lightweight `ci_remediations` row read for test-target evidence matching.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CandidateCiRemediation {
    pub id: String,
    pub work_item_id: String,
    pub pr_url: String,
    pub pr_number: i64,
    pub head_sha_at_trigger: String,
    pub head_sha_after: Option<String>,
    pub failed_checks: String,
    pub failure_detail: Option<String>,
    pub log_excerpt: Option<String>,
    pub created_at: i64,
}

/// Lightweight `ci_main_red_waits` row read for main build lookup.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CandidateMainRedWait {
    pub repo_slug: String,
    pub check_name: String,
    pub failing_main_sha: String,
    pub failing_main_build_url: Option<String>,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Result of checking a broken-main exception during delta-review approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokenMainApprovalOutcome {
    /// No active `awaiting_review` broken-main exception exists for this head.
    NotApplicable,
    /// Reviewer positively confirmed the exception criteria; continue request.
    Approved,
    /// Reviewer did not confirm the exception criteria; request was ended.
    RejectedAndEnded,
}

pub fn format_names(items: &[String]) -> String {
    items.join(", ")
}

fn short_detail_list(tests: &[String], files: &[String]) -> String {
    format!("{} (files: {})", format_names(tests), format_names(files))
}

pub fn reviewing_detail(tests: &[String], files: &[String]) -> String {
    format!(
        "{MERGE_INTENT_REVIEWING_BROKEN_MAIN_TEST_PREFIX}{}",
        short_detail_list(tests, files)
    )
}

pub fn continued_detail(tests: &[String], files: &[String]) -> String {
    format!(
        "{MERGE_INTENT_CONTINUED_BROKEN_MAIN_TEST_PREFIX}{}",
        short_detail_list(tests, files)
    )
}

fn parse_epoch_col(raw: &str) -> i64 {
    raw.trim().parse::<i64>().unwrap_or(0)
}

fn map_remediation_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<CandidateCiRemediation> {
    let created_raw: String = row.get(9)?;
    Ok(CandidateCiRemediation {
        id: row.get(0)?,
        work_item_id: row.get(1)?,
        pr_url: row.get(2)?,
        pr_number: row.get(3)?,
        head_sha_at_trigger: row.get(4)?,
        head_sha_after: row.get(5)?,
        failed_checks: row.get(6)?,
        failure_detail: row.get(7)?,
        log_excerpt: row.get(8)?,
        created_at: parse_epoch_col(&created_raw),
    })
}

fn map_exception_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BrokenMainTestException> {
    let files_raw: String = row.get(3)?;
    let tests_raw: String = row.get(4)?;
    let evidence_raw: String = row.get(5)?;
    let comparison_raw: Option<String> = row.get(6)?;
    Ok(BrokenMainTestException {
        intent_id: row.get(0)?,
        head_sha: row.get(1)?,
        approved_head_sha: row.get(2)?,
        out_of_scope_files: serde_json::from_str(&files_raw).unwrap_or_default(),
        tests: serde_json::from_str(&tests_raw).unwrap_or_default(),
        evidence: serde_json::from_str(&evidence_raw).unwrap_or_default(),
        comparison: comparison_raw.and_then(|raw| serde_json::from_str(&raw).ok()),
        status: row.get(7)?,
        rejection_reason: row.get(8)?,
        created_at: row.get(9)?,
        decided_at: row.get(10)?,
    })
}

const EXCEPTION_SELECT_COLS: &str = "intent_id, head_sha, approved_head_sha, out_of_scope_files_json, tests_json, \
     evidence_json, comparison_json, status, rejection_reason, created_at, decided_at";

pub(crate) fn awaiting_exception_in(
    conn: &Connection,
    intent_id: &str,
    head_sha: &str,
) -> Result<Option<BrokenMainTestException>> {
    if !crate::schema_init::table_exists(conn, "merge_intent_broken_main_exceptions")? {
        return Ok(None);
    }
    conn.query_row(
        &format!(
            "SELECT {EXCEPTION_SELECT_COLS}
               FROM merge_intent_broken_main_exceptions
              WHERE intent_id = ?1 AND head_sha = ?2 AND status = 'awaiting_review'"
        ),
        params![intent_id, head_sha.trim()],
        map_exception_row,
    )
    .optional()
    .map_err(Into::into)
}

fn verdict_broken_main_approved_in(conn: &Connection, batch_id: &str) -> Result<Option<bool>> {
    let payload_json: Option<String> = conn
        .query_row(
            "SELECT wp.payload_json
               FROM pr_review_batches b
               JOIN worker_proposals wp ON wp.id = b.final_verdict_proposal_id
              WHERE b.id = ?1",
            [batch_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = payload_json else {
        return Ok(None);
    };
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(val) => val,
        Err(_) => return Ok(None),
    };
    Ok(parsed
        .get("verdict")
        .and_then(|v| v.get("broken_main_test_fix_approved"))
        .and_then(serde_json::Value::as_bool))
}

/// Check the stored verdict of `batch_id` (if known) when approving a
/// broken-main test-fix exception from settlement.
pub(crate) fn latest_verdict_broken_main_approved_in(
    conn: &Connection,
    work_item_id: &str,
    head_sha: &str,
) -> Result<Option<bool>> {
    let batch_id: Option<String> = conn
        .query_row(
            "SELECT id FROM pr_review_batches
              WHERE cycle_root_id = ?1
                AND phase = 'pre_merge'
                AND target_sha = ?2
                AND status = 'completed'
              ORDER BY generation DESC, created_at DESC
              LIMIT 1",
            params![work_item_id, head_sha.trim()],
            |row| row.get(0),
        )
        .optional()?;
    match batch_id {
        Some(id) => verdict_broken_main_approved_in(conn, &id),
        None => Ok(None),
    }
}

/// Approve or reject an active `awaiting_review` broken-main test-fix exception
/// inside an existing transaction. Returns `NotApplicable` when no exception
/// exists for `(intent_id, head_sha)`.
pub(crate) fn finalize_on_clean_review_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    work_item_id: &str,
    intent_id: &str,
    head_sha: &str,
    approved_flag: Option<bool>,
) -> Result<BrokenMainApprovalOutcome> {
    let Some(exc) = awaiting_exception_in(tx, intent_id, head_sha)? else {
        return Ok(BrokenMainApprovalOutcome::NotApplicable);
    };
    if approved_flag == Some(true) {
        let detail = continued_detail(&exc.tests, &exc.out_of_scope_files);
        tx.execute(
            "UPDATE merge_intent_broken_main_exceptions
                SET status = 'approved',
                    decided_at = unixepoch()
              WHERE intent_id = ?1 AND head_sha = ?2",
            params![intent_id, head_sha],
        )?;
        tx.execute(
            "UPDATE merge_intents
                SET detail = ?2
              WHERE id = ?1 AND status = 'active'",
            params![intent_id, detail],
        )?;
        let audit_detail = format!(
            "Continued merge request for broken-main test fix. Test(s): {}. Out-of-scope file(s): {}. Evidence: {}.",
            format_names(&exc.tests),
            format_names(&exc.out_of_scope_files),
            exc.evidence
                .iter()
                .map(BrokenMainEvidence::display_citation)
                .collect::<Vec<_>>()
                .join("; "),
        );
        tx.execute(
            "INSERT INTO task_status_audit
                (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
             SELECT id, 'merge_intent',
                json_object('event', ?2, 'pr_url', pr_url, 'head_sha', ?3, 'surface', 'engine_internal', 'intent_id', ?4),
                'engine', strftime('%s', 'now'), 'broken_main_test_exception', 'broken_main_test_fix', ?5
               FROM tasks WHERE id = ?1",
            params![
                work_item_id,
                MergeLedgerEvent::BrokenMainTestContinued.as_str(),
                head_sha,
                intent_id,
                audit_detail,
            ],
        )?;
        crate::board_notifications::stage_task_board_change(pending, tx, work_item_id)?;
        return Ok(BrokenMainApprovalOutcome::Approved);
    }
    let reason = if approved_flag == Some(false) {
        format!(
            "Condition 3 not met: delta review rejected the out-of-scope broken-main test fix for {} (files: {}). Review these changes before requesting the merge again.",
            format_names(&exc.tests),
            format_names(&exc.out_of_scope_files),
        )
    } else {
        format!(
            "Condition 3 not met: delta review did not explicitly confirm that the out-of-scope files ({}) only fix {} without weakening the test or changing product behavior. Review these changes before requesting the merge again.",
            format_names(&exc.out_of_scope_files),
            format_names(&exc.tests),
        )
    };
    reject_and_end_in_tx(tx, pending, &exc, &reason)?;
    Ok(BrokenMainApprovalOutcome::RejectedAndEnded)
}

/// Reject an active `awaiting_review` broken-main test-fix exception and end
/// the merge request with `MergeRequestEndReason::OutsideScope`.
pub(crate) fn reject_and_end_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    exc: &BrokenMainTestException,
    reason_detail: &str,
) -> Result<bool> {
    tx.execute(
        "UPDATE merge_intent_broken_main_exceptions
            SET status = 'rejected',
                rejection_reason = ?3,
                decided_at = unixepoch()
          WHERE intent_id = ?1 AND head_sha = ?2 AND status = 'awaiting_review'",
        params![exc.intent_id, exc.head_sha, reason_detail],
    )?;
    let note = MergeRequestEnded::builder()
        .reason(MergeRequestEndReason::OutsideScope)
        .files(exc.out_of_scope_files.clone())
        .approved_head(&exc.approved_head_sha)
        .repaired_head(&exc.head_sha)
        .detail(reason_detail)
        .maybe_comparison(exc.comparison.clone())
        .build();
    crate::merge_request_ended::end_in_tx(tx, pending, &exc.intent_id, &note)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Return CI remediations on `(intent.work_item_id, intent.pr_url)` that
    /// directly produced `head` (never an earlier already-approved repair).
    pub fn repair_ci_remediations_for_head(
        &self,
        intent: &MergeIntent,
        head: &str,
    ) -> Result<Vec<CandidateCiRemediation>> {
        let head = head.trim();
        let conn = self.connect()?;
        if !crate::schema_init::table_exists(&conn, "ci_remediations")? {
            return Ok(Vec::new());
        }
        let approved = intent.approved_head_sha.as_deref().unwrap_or("");
        let mut stmt = conn.prepare(
            "SELECT a.id, a.work_item_id, a.pr_url, a.pr_number, a.head_sha_at_trigger,
                    a.head_sha_after, a.failed_checks, a.failure_detail, a.log_excerpt, a.created_at
               FROM ci_remediations a
              WHERE a.work_item_id = ?1
                AND a.pr_url = ?2
                AND CAST(a.created_at AS INTEGER) >= CAST(?3 AS INTEGER)
                AND NULLIF(TRIM(a.head_sha_at_trigger), '') != ?4
                AND NOT EXISTS (
                    SELECT 1 FROM merge_intents mi
                     WHERE mi.id = ?6
                       AND mi.last_dequeue_at IS NOT NULL
                       AND (a.finished_at IS NULL OR CAST(a.finished_at AS INTEGER) < mi.last_dequeue_at)
                )
                AND (
                    NULLIF(TRIM(a.head_sha_after), '') = ?4
                    OR EXISTS (
                        SELECT 1 FROM work_executions e
                         WHERE e.work_item_id = a.revision_task_id
                           AND e.kind = 'revision_implementation'
                           AND e.status = 'completed'
                           AND NULLIF(TRIM(e.pr_head_after), '') = ?4
                           AND NULLIF(TRIM(e.pr_head_before), '') IS NOT NULL
                           AND NULLIF(TRIM(e.pr_head_before), '') != ?4
                           AND (?5 = '' OR NULLIF(TRIM(e.pr_head_before), '') = ?5 OR NULLIF(TRIM(a.head_sha_at_trigger), '') = ?5)
                    )
                )
                AND NOT EXISTS (
                    SELECT 1 FROM merge_intent_broken_main_exceptions prev
                     WHERE prev.intent_id = ?6
                       AND prev.status = 'approved'
                       AND prev.head_sha != ?4
                       AND NULLIF(TRIM(a.head_sha_after), '') = prev.head_sha
                )
              ORDER BY CAST(a.created_at AS INTEGER) DESC, a.id DESC",
        )?;
        let rows = stmt.query_map(
            params![
                intent.work_item_id,
                intent.pr_url,
                intent.requested_at,
                head,
                approved,
                intent.id
            ],
            map_remediation_row,
        )?;
        collect_rows(rows)
    }

    /// Return recent CI remediations on other PRs in the same product within
    /// `window_secs` of `reference_epoch`. Excludes this work item, this PR
    /// URL, and heads matching `approved_head` or `repaired_head`.
    pub fn recent_other_pr_ci_remediations(
        &self,
        intent: &MergeIntent,
        repaired_head: &str,
        window_secs: i64,
        reference_epoch: i64,
    ) -> Result<Vec<CandidateCiRemediation>> {
        let conn = self.connect()?;
        if !crate::schema_init::table_exists(&conn, "ci_remediations")? {
            return Ok(Vec::new());
        }
        let product_id: Option<String> = conn
            .query_row(
                "SELECT product_id FROM tasks WHERE id = ?1",
                [&intent.work_item_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(product_id) = product_id else {
            return Ok(Vec::new());
        };
        let approved = intent.approved_head_sha.as_deref().unwrap_or("");
        let mut stmt = conn.prepare(
            "SELECT a.id, a.work_item_id, a.pr_url, a.pr_number, a.head_sha_at_trigger,
                    a.head_sha_after, a.failed_checks, a.failure_detail, a.log_excerpt, a.created_at
               FROM ci_remediations a
              WHERE a.product_id = ?1
                AND a.work_item_id != ?2
                AND LOWER(a.pr_url) != LOWER(?3)
                AND NULLIF(TRIM(a.head_sha_at_trigger), '') != ?4
                AND (?5 = '' OR NULLIF(TRIM(a.head_sha_at_trigger), '') != ?5)
                AND ABS(CAST(a.created_at AS INTEGER) - ?6) <= ?7
              ORDER BY CAST(a.created_at AS INTEGER) DESC, a.id DESC
              LIMIT 50",
        )?;
        let rows = stmt.query_map(
            params![
                product_id,
                intent.work_item_id,
                intent.pr_url,
                repaired_head.trim(),
                approved.trim(),
                reference_epoch,
                window_secs,
            ],
            map_remediation_row,
        )?;
        collect_rows(rows)
    }

    /// Return recent `ci_main_red_waits` rows (including recently resolved or
    /// cleared waits) for `repo_slug` within `window_secs` of `reference_epoch`.
    pub fn recent_main_red_waits_for_repo(
        &self,
        repo_slug: &str,
        window_secs: i64,
        reference_epoch: i64,
    ) -> Result<Vec<CandidateMainRedWait>> {
        let conn = self.connect()?;
        if !crate::schema_init::table_exists(&conn, "ci_main_red_waits")? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(
            "SELECT repo_slug, check_name, failing_main_sha, failing_main_build_url,
                    status, created_at, updated_at
               FROM ci_main_red_waits
              WHERE LOWER(repo_slug) = LOWER(?1)
                AND ABS(CAST(updated_at AS INTEGER) - ?2) <= ?3
              ORDER BY CAST(updated_at AS INTEGER) DESC, id DESC
              LIMIT 20",
        )?;
        let rows = stmt.query_map(params![repo_slug, reference_epoch, window_secs], |row| {
            let created_raw: String = row.get(5)?;
            let updated_raw: String = row.get(6)?;
            Ok(CandidateMainRedWait {
                repo_slug: row.get(0)?,
                check_name: row.get(1)?,
                failing_main_sha: row.get(2)?,
                failing_main_build_url: row.get(3)?,
                status: row.get(4)?,
                created_at: parse_epoch_col(&created_raw),
                updated_at: parse_epoch_col(&updated_raw),
            })
        })?;
        collect_rows(rows)
    }

    /// Record an eligible broken-main test-fix exception and hold `intent_id`
    /// in `awaiting_delta_review` in a single transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn record_broken_main_test_exception_awaiting_review(
        &self,
        intent_id: &str,
        approved_head_sha: &str,
        head_sha: &str,
        out_of_scope_files: &[String],
        tests: &[String],
        evidence: &[BrokenMainEvidence],
        comparison: Option<&MergeRepairComparison>,
    ) -> Result<bool> {
        let head = head_sha.trim();
        if head.is_empty() || out_of_scope_files.is_empty() || tests.is_empty() || evidence.is_empty() {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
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
        let detail = reviewing_detail(tests, out_of_scope_files);
        tx.execute(
            "INSERT INTO merge_intent_broken_main_exceptions
                (intent_id, head_sha, approved_head_sha, out_of_scope_files_json, tests_json,
                 evidence_json, comparison_json, status, rejection_reason, created_at, decided_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'awaiting_review', NULL, unixepoch(), NULL)
             ON CONFLICT(intent_id, head_sha) DO UPDATE
             SET approved_head_sha = excluded.approved_head_sha,
                 out_of_scope_files_json = excluded.out_of_scope_files_json,
                 tests_json = excluded.tests_json,
                 evidence_json = excluded.evidence_json,
                 comparison_json = excluded.comparison_json,
                 status = 'awaiting_review',
                 rejection_reason = NULL,
                 decided_at = NULL",
            params![
                intent_id,
                head,
                approved_head_sha,
                serde_json::to_string(out_of_scope_files)?,
                serde_json::to_string(tests)?,
                serde_json::to_string(evidence)?,
                comparison.map(serde_json::to_string).transpose()?,
            ],
        )?;
        tx.execute(
            "UPDATE merge_intents
                SET reason = ?2,
                    detail = ?3,
                    decided_head_sha = ?4,
                    fix_owed_since = NULL
              WHERE id = ?1 AND status = 'active'",
            params![intent_id, MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, detail, head],
        )?;
        tx.execute(
            "INSERT INTO merge_intent_review_attempts(intent_id, head_sha, attempts, last_attempt, error_class, detail)
             VALUES (?1, ?2, 0, unixepoch(), ?3, '')
             ON CONFLICT(intent_id, head_sha) DO UPDATE
             SET attempts = CASE WHEN error_class IN (?3, 'delta_dispatch_error') THEN attempts ELSE 0 END,
                 last_attempt = CASE WHEN error_class IN (?3, 'delta_dispatch_error') THEN last_attempt ELSE unixepoch() END,
                 error_class = CASE WHEN error_class = 'delta_dispatch_error' THEN error_class ELSE ?3 END,
                 detail = CASE WHEN error_class = ?3 THEN detail ELSE '' END",
            params![
                intent_id,
                head,
                crate::merge_intent_continuation::DELTA_REVIEW_ERROR_CLASS,
            ],
        )?;
        let mut pending = PendingEvents::new();
        crate::board_notifications::stage_task_board_change(&mut pending, &tx, &work_item_id)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(true)
    }

    /// Look up the active `awaiting_review` broken-main test-fix exception for
    /// a work item's active merge intent at `head_sha` (used by reviewer spawn).
    pub fn active_broken_main_test_exception_for_item(
        &self,
        work_item_id: &str,
        head_sha: &str,
    ) -> Result<Option<BrokenMainTestException>> {
        let conn = self.connect()?;
        if !crate::schema_init::table_exists(&conn, "merge_intent_broken_main_exceptions")? {
            return Ok(None);
        }
        conn.query_row(
            &format!(
                "SELECT {}
                   FROM merge_intent_broken_main_exceptions e
                   JOIN merge_intents i ON i.id = e.intent_id
                  WHERE i.work_item_id = ?1
                    AND i.status = 'active'
                    AND i.reason = ?2
                    AND e.head_sha = ?3
                    AND e.status = 'awaiting_review'
                  LIMIT 1",
                EXCEPTION_SELECT_COLS
                    .split(", ")
                    .map(|c| format!("e.{c}"))
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
            params![work_item_id, MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, head_sha.trim()],
            map_exception_row,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Look up an active `awaiting_review` broken-main test-fix exception for
    /// `(intent_id, head_sha)`.
    pub fn awaiting_broken_main_test_exception(
        &self,
        intent_id: &str,
        head_sha: &str,
    ) -> Result<Option<BrokenMainTestException>> {
        awaiting_exception_in(&*self.connect()?, intent_id, head_sha)
    }

    /// Look up any broken-main test-fix exception row for `(intent_id, head_sha)`.
    pub fn broken_main_test_exception(
        &self,
        intent_id: &str,
        head_sha: &str,
    ) -> Result<Option<BrokenMainTestException>> {
        let conn = self.connect()?;
        if !crate::schema_init::table_exists(&conn, "merge_intent_broken_main_exceptions")? {
            return Ok(None);
        }
        conn.query_row(
            &format!(
                "SELECT {EXCEPTION_SELECT_COLS}
                   FROM merge_intent_broken_main_exceptions
                  WHERE intent_id = ?1 AND head_sha = ?2"
            ),
            params![intent_id, head_sha.trim()],
            map_exception_row,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Reject an active `awaiting_review` broken-main test-fix exception and
    /// end its merge request as `OutsideScope` with `reason_detail`.
    pub fn reject_broken_main_test_exception_and_end(
        &self,
        intent_id: &str,
        head_sha: &str,
        reason_detail: &str,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(exc) = awaiting_exception_in(&tx, intent_id, head_sha)? else {
            return Ok(false);
        };
        let mut pending = PendingEvents::new();
        let ended = reject_and_end_in_tx(&tx, &mut pending, &exc, reason_detail)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(ended)
    }
}
