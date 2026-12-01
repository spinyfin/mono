//! Eligibility shared by review recovery and its board projection.
use super::review_batches::{MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS, NO_BATCH_MEMBER_STARTED};
use super::*;
use boss_protocol::{ReviewBatch, ReviewBatchPhase, ReviewBatchStatus};

/// Whether a failed pre-merge batch may be replaced at the same target: it
/// never produced a consolidated (non-`stale_head`) verdict. `automatic`
/// additionally bounds it by [`MAX_AUTOMATIC_PRE_MERGE_BATCH_GENERATIONS`] and
/// leaves a root carrying a dispatch-failure stamp to the recovery sweep, so
/// the deferred-admission poller cannot burn the budget on generations that
/// fail pre-start during an outage; recovery (`automatic = false`) is bounded
/// by the sweep's churn guard instead. A `completed` batch is a terminal
/// decision and needs an explicit review start. The SQL twin is
/// [`super::review_batches::pre_merge_review_needs_readmission_sql`].
pub(super) fn failed_batch_is_remintable_in(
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
            params![batch.id, super::review_verdicts::REVIEW_GATE_OUTCOME_STALE_HEAD],
            |_| Ok(()),
        )
        .optional()?;
    Ok(settled.is_none())
}

/// Stamped pre-start failures are owed recovery regardless of generation cap.
pub(super) fn dispatch_failed_review_due_sql(root: &str) -> String {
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
