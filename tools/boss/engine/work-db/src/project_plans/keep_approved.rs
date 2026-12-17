//! Keep an approved project plan approved when a design or design revision
//! resubmits the same plan.
//!
//! An approval covers a set of plan entries, not a PR head or a version of the
//! plan-review rules. A doc-only design revision moves the PR head and may run
//! after the review rules changed; resubmitting the unchanged entries must not
//! reopen review, spend a review round, or raise an owner card. Any change to
//! the entries, edges or merge-order hints is reviewed as usual.
//!
//! Gated by the `project_plan_keep_approved_entries` kill switch, mirrored into
//! the `metadata` table so the submission transaction can read it.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{format_project_plan_decision_reason, load_project_plan_in_tx};
use crate::proposal_apply;
use anyhow::Result;
use boss_protocol::{ProjectPlan, ProjectPlanRecord, ProjectPlanReviewStatus, ProjectPlanValidationContext};

pub(crate) const PROJECT_PLAN_KEEP_APPROVED_ENTRIES_METADATA_KEY: &str = "project_plan_keep_approved_entries";

/// The mirrored kill switch; absent metadata means on (the flag's default).
pub(crate) fn keep_approved_entries_enabled(conn: &Connection) -> Result<bool> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [PROJECT_PLAN_KEEP_APPROVED_ENTRIES_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(!matches!(raw.as_deref(), Some("false" | "0" | "off")))
}

/// Whether two plans describe the same work: the same entries (in order),
/// dependency edges and merge-order hints. The free-text `notes` and the
/// author's `confidence` describe the plan rather than change it, so they are
/// not compared; the design document's text never enters the plan at all.
pub(crate) fn same_plan_entries(approved: &ProjectPlan, submitted: &ProjectPlan) -> bool {
    approved.entries == submitted.entries
        && approved.edges == submitted.edges
        && approved.merge_order_hints == submitted.merge_order_hints
}

/// The identity of the submission being applied.
pub(super) struct Resubmission<'a> {
    pub plan: &'a ProjectPlan,
    pub context: &'a ProjectPlanValidationContext,
    pub execution_id: &'a str,
    pub proposal_id: &'a str,
    pub now: &'a str,
}

/// If `previous` is approved and `submission` carries the same entries, keep
/// the approval: rebind the stored plan to the new proposal, execution and PR
/// head, supersede the older proposal envelope, and return the applied
/// decision. The stored plan, review round, verdict and history are untouched,
/// and no review event or owner card is created. Returns `None` when the
/// normal submission path must run.
pub(super) fn keep_approved_plan_in_tx(
    tx: &Transaction<'_>,
    previous: &ProjectPlanRecord,
    submission: &Resubmission<'_>,
) -> Result<Option<proposal_apply::ApplyDecision>> {
    if previous.review.status != ProjectPlanReviewStatus::Approved
        || !same_plan_entries(&previous.plan, submission.plan)
        || !keep_approved_entries_enabled(tx)?
    {
        return Ok(None);
    }
    Ok(Some(rebind_approved_plan_in_tx(
        tx,
        previous,
        submission,
        "replaced by a resubmission of the same approved project plan entries",
        "entries unchanged from the approved plan — approval kept, no new editorial review queued",
    )?))
}

/// Rebind an approved plan without changing its review state or history.
/// Both same-head deduplication and unchanged-entry submissions use this path.
pub(super) fn rebind_approved_plan_in_tx(
    tx: &Transaction<'_>,
    previous: &ProjectPlanRecord,
    submission: &Resubmission<'_>,
    superseded_note: &str,
    decision_note: &str,
) -> Result<proposal_apply::ApplyDecision> {
    let design_task_id = &submission.context.design_task_id;
    tx.execute(
        "UPDATE worker_proposals
         SET state = 'superseded', decided_by = 'policy',
             decision_reason = ?4,
             decided_at = ?3
         WHERE kind = 'project_plan' AND id IN (
             SELECT proposal_id FROM project_plan_proposals WHERE design_task_id = ?1
         )
           AND state = 'applied' AND id != ?2",
        params![design_task_id, submission.proposal_id, submission.now, superseded_note],
    )?;
    tx.execute(
        "UPDATE project_plan_proposals
         SET proposal_id = ?2,
             submitted_execution_id = ?3,
             pr_url = ?4,
             pr_head_sha = ?5,
             updated_at = ?6
         WHERE design_task_id = ?1",
        params![
            design_task_id,
            submission.proposal_id,
            submission.execution_id,
            submission.context.pr_url,
            submission.context.pr_head_sha,
            submission.now,
        ],
    )?;
    let updated = load_project_plan_in_tx(tx, design_task_id)?.unwrap_or_else(|| previous.clone());
    let reason = format_project_plan_decision_reason(&updated, Some(decision_note));
    Ok(proposal_apply::ApplyDecision::Applied(
        proposal_apply::ApplyOutcome::builder()
            .applied_ref(design_task_id.clone())
            .decision_reason(reason)
            .build(),
    ))
}
