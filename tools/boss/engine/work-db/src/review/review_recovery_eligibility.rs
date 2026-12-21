//! Eligibility shared by review recovery and its board projection.
use crate::review_batches::{MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS, NO_BATCH_MEMBER_STARTED};
use crate::*;
use boss_protocol::{ReviewBatch, ReviewBatchPhase, ReviewBatchStatus};

/// Whether a failed pre-merge batch may be replaced at the same target: it
/// never produced a consolidated (non-`stale_head`) verdict. `automatic`
/// additionally bounds it by [`MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS`] and
/// leaves a root carrying a dispatch-failure stamp to the recovery sweep, so
/// the deferred-admission poller cannot burn the budget on generations that
/// fail pre-start during an outage; recovery (`automatic = false`) is bounded
/// by the sweep's churn guard instead. A `completed` batch is a terminal
/// decision and needs an explicit review start. The SQL twin is
/// [`crate::review_batches::pre_merge_review_needs_readmission_sql`].
pub(crate) fn failed_batch_is_remintable_in(
    conn: &rusqlite::Connection,
    batch: &ReviewBatch,
    automatic: bool,
) -> Result<bool> {
    if batch.phase != ReviewBatchPhase::PreMerge || batch.status != ReviewBatchStatus::Failed {
        return Ok(false);
    }
    if automatic
        && (batch.generation >= MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS
            || conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND dispatch_failed_reason IS NOT NULL)",
                params![batch.cycle_root_id],
                |row| row.get::<_, bool>(0),
            )?)
    {
        return Ok(false);
    }
    if !automatic
        && !conn.query_row(
            &format!("SELECT {NO_BATCH_MEMBER_STARTED} FROM pr_review_batches b WHERE b.id = ?1"),
            [&batch.id],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Ok(false);
    }
    let settled: Option<()> = conn
        .query_row(
            "SELECT 1 FROM pr_review_verdicts WHERE batch_id = ?1 AND gate_outcome != ?2 LIMIT 1",
            params![batch.id, crate::review_verdicts::REVIEW_GATE_OUTCOME_STALE_HEAD],
            |_| Ok(()),
        )
        .optional()?;
    Ok(settled.is_none())
}

/// Stamped pre-start failures are owed recovery regardless of generation cap.
pub(crate) fn dispatch_failed_review_due_sql(root: &str) -> String {
    format!(
        "EXISTS(SELECT 1 FROM tasks recovery_root JOIN pr_review_batches b ON b.cycle_root_id = recovery_root.id
        WHERE recovery_root.id = {root} AND recovery_root.dispatch_failed_reason IS NOT NULL
          AND recovery_root.pr_url = b.pr_url AND recovery_root.status IN ('todo', 'in_review', 'active')
          AND b.phase = 'pre_merge' AND b.status = 'failed'
          AND NOT EXISTS(SELECT 1 FROM pr_review_verdicts v WHERE v.batch_id = b.id
              AND v.gate_outcome != 'stale_head')
          AND {NO_BATCH_MEMBER_STARTED}
          AND NOT EXISTS(SELECT 1 FROM pr_review_batches n WHERE n.cycle_root_id = b.cycle_root_id
              AND n.phase = b.phase AND n.generation > b.generation))"
    )
}

/// Selected guide attempt that failed before start, is still the newest epoch,
/// and has no version at the comparison head. `extra_and` is interpolated
/// inside the EXISTS (the sweep adds its cooldown here).
pub(crate) fn owed_pre_start_failed_guide_sql(root_expr: &str, extra_and: &str) -> String {
    format!(
        "EXISTS(SELECT 1 FROM pr_review_guide_attempts a
         JOIN pr_review_guide_source_series s ON s.id = a.series_id
         JOIN tasks owed_guide_root ON owed_guide_root.id = s.root_task_id
           AND owed_guide_root.pr_url = s.canonical_pr_url
         JOIN pr_review_guide_source_comparisons c ON c.id = a.comparison_id
         WHERE s.root_task_id = {root_expr}
           AND s.selected_comparison_id = a.comparison_id
           AND a.status = 'failed' AND a.failed_pre_start = 1
           {extra_and}
           AND NOT EXISTS (SELECT 1 FROM pr_review_guide_attempts n
               WHERE n.series_id = a.series_id AND n.request_epoch > a.request_epoch)
           AND NOT EXISTS (
               SELECT 1 FROM pr_review_guide_versions v
               JOIN pr_review_guide_source_comparisons p ON p.id = v.comparison_id
               WHERE v.series_id = s.id AND p.head_sha = c.head_sha))"
    )
}

/// Executions whose `work_item_id` is the item, union guide executions whose
/// series root is the item.
pub(crate) fn item_and_guide_execution_ids_sql(item_expr: &str) -> String {
    format!(
        "SELECT id FROM work_executions WHERE work_item_id = {item_expr}
         UNION SELECT a.execution_id FROM pr_review_guide_attempts a
         JOIN pr_review_guide_source_series s ON s.id = a.series_id
         WHERE s.root_task_id = {item_expr}"
    )
}

/// Inverse of [`item_and_guide_execution_ids_sql`]: the item id of an
/// execution, or the series root when the execution is a review guide.
pub(crate) fn item_and_guide_roots_for_execution_sql(execution_expr: &str) -> String {
    format!(
        "SELECT work_item_id FROM work_executions WHERE id = {execution_expr} AND kind <> 'progression'
         UNION SELECT s.root_task_id FROM pr_review_guide_attempts a
         JOIN pr_review_guide_source_series s ON s.id = a.series_id
         WHERE a.execution_id = {execution_expr}"
    )
}

/// SQL boolean over a cycle-root id expression (`cycle_root_expr` is spliced
/// verbatim — pass a column reference, never user input): true when that
/// root's NEWEST pre-merge batch leaves the PR head needing a fresh review
/// that nothing else will schedule:
///
/// - a standing merge request with pre-merge review history has an observed
///   head with no batch or verdict, including a merge-flow push after an older
///   review completed successfully. This standing-request disjunct is the
///   `merge_review_standing_request_readmission` kill switch: when its
///   mirrored metadata value is false, only the two batch-state arms of this
///   predicate can admit a review; or
/// - it `failed` without a consolidated verdict and is under
///   [`MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS`] and its root carries no dispatch-failure stamp (the Rust twin is
///   [`failed_batch_is_remintable_in`]), so `enqueue` will
///   mint the next generation at the same head — or a generation-1 batch at
///   the new head if it has since moved; or
/// - it `completed` with a [`crate::review_verdicts::REVIEW_GATE_OUTCOME_STALE_HEAD`]
///   verdict: the head had already moved when its verdict landed, so the
///   current head is unreviewed and `enqueue` creates its batch.
///
/// Keyed on the newest batch so it switches off the moment a replacement
/// batch exists in any status, and never re-fires once the cap is reached —
/// the condition is self-limiting, so a candidate query may splice it with
/// no inertia cutoff and no attention marker. A skip recorded for the
/// current PR head suppresses automatic readmission while skip settlement
/// is enabled, except when retrying an explicitly requested batch.
pub(crate) fn pre_merge_review_needs_readmission_sql(cycle_root_expr: &str) -> String {
    // First review admission remains owned by the normal completion/request
    // paths. Readmission continues an existing cycle, including legacy verdicts.
    // Check the newest batch first so rows that already need readmission
    // short-circuit; CASE skips materializing the active-intent set when no
    // merge requests are active.
    let authorizes_skip_head =
        super::merge_request_review_policy::authorizes_head_review_sql(cycle_root_expr, Some("skip_head.pr_head_sha"));
    let authorizes_requested_head =
        super::merge_request_review_policy::authorizes_head_review_sql("requested.id", Some("requested.pr_head_sha"));
    format!(
        "(EXISTS (
            SELECT 1 FROM pr_review_batches newest
            WHERE newest.id = (
                SELECT latest.id FROM pr_review_batches latest
                WHERE latest.cycle_root_id = {cycle_root_expr}
                  AND latest.phase = 'pre_merge'
                ORDER BY latest.created_at DESC, latest.generation DESC, latest.id DESC
                LIMIT 1
            )
            AND (NOT ({skip_enabled}) OR NOT EXISTS (
                SELECT 1 FROM pr_review_verdicts skip
                JOIN tasks skip_head ON skip_head.id = {cycle_root_expr}
                WHERE skip.work_item_id = {cycle_root_expr}
                  AND skip.head_sha = skip_head.pr_head_sha
                  AND skip.gate_outcome IN ({skips})
                  AND NOT (newest.explicit = 1 AND newest.target_sha = skip.head_sha)
                  AND NOT ({authorizes_skip_head} AND skip.gate_outcome = '{skipped_cycle_cap}')
            ))
            AND (
                (
                    newest.status = 'failed'
                    AND newest.generation < {cap}
                    AND NOT EXISTS (
                        SELECT 1 FROM tasks stamped
                        WHERE stamped.id = {cycle_root_expr} AND stamped.dispatch_failed_reason IS NOT NULL
                    )
                    AND NOT EXISTS (
                        SELECT 1 FROM pr_review_verdicts settled
                        WHERE settled.batch_id = newest.id AND settled.gate_outcome != '{stale_head}'
                    )
                )
                OR (
                    newest.status = 'completed'
                    AND EXISTS (
                        SELECT 1 FROM pr_review_verdicts rv
                        WHERE rv.batch_id = newest.id AND rv.gate_outcome = '{stale_head}'
                    )
                )
            )
        ) OR (CASE WHEN ({standing_request_readmission} OR {merge_request_review_enabled})
              AND EXISTS (SELECT 1 FROM merge_intents WHERE status = 'active')
          THEN {cycle_root_expr} IN (
            SELECT intent.work_item_id FROM merge_intents intent
            CROSS JOIN tasks requested ON requested.id = intent.work_item_id
            WHERE intent.status = 'active' AND +requested.pr_url = intent.pr_url
              AND NULLIF(TRIM(requested.pr_head_sha), '') IS NOT NULL
              AND (
                  (
                      {standing_request_readmission}
                      AND (NOT {merge_request_review_enabled}
                           OR {authorizes_requested_head}
                           OR NOT (COALESCE(intent.reason, '') = 'waiting_for_checks'
                                   AND COALESCE(intent.approved_head_sha, '') = requested.pr_head_sha))
                  )
                  OR (
                      {authorizes_requested_head}
                      AND EXISTS (
                          SELECT 1 FROM pr_review_verdicts capped
                          WHERE capped.work_item_id = requested.id
                            AND capped.head_sha = requested.pr_head_sha
                            AND capped.gate_outcome = '{skipped_cycle_cap}'
                      )
                  )
              )
              AND (EXISTS (SELECT 1 FROM pr_review_batches prior
                      WHERE prior.cycle_root_id = requested.id AND prior.phase = 'pre_merge'
                        AND prior.pr_url = requested.pr_url)
                   OR EXISTS (SELECT 1 FROM pr_review_verdicts prior
                      WHERE prior.work_item_id = requested.id))
              AND NOT EXISTS (SELECT 1 FROM pr_review_batches current
                  WHERE current.cycle_root_id = requested.id AND current.phase = 'pre_merge'
                    AND current.pr_url = requested.pr_url AND current.target_sha = requested.pr_head_sha)
              AND NOT EXISTS (SELECT 1 FROM pr_review_verdicts current
                  WHERE current.work_item_id = requested.id AND current.head_sha = requested.pr_head_sha
                    AND current.gate_outcome != '{stale_head}'
                    AND NOT ({authorizes_requested_head} AND current.gate_outcome = '{skipped_cycle_cap}'))
        ) ELSE 0 END))",
        cap = MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS,
        stale_head = crate::review_verdicts::REVIEW_GATE_OUTCOME_STALE_HEAD,
        skipped_cycle_cap = crate::review_verdicts::REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
        skips = crate::review_verdicts::skipped_gate_outcomes_sql(),
        skip_enabled = crate::review_skip_policy::ENABLED_SQL,
        standing_request_readmission = super::merge_review_admission_policy::ENABLED_SQL,
        merge_request_review_enabled = super::merge_request_review_policy::ENABLED_SQL,
    )
}
