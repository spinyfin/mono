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

use super::{active_project_plan_review_event_in_tx, format_project_plan_decision_reason, load_project_plan_in_tx};
use crate::proposal_apply;
use anyhow::Result;
use boss_protocol::{
    ProjectPlan, ProjectPlanMergeDisclosures, ProjectPlanRecord, ProjectPlanReviewStatus, ProjectPlanValidationContext,
};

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

/// If `submission` carries the same entries as `previous`, keep the stored
/// review state: rebind proposal, execution and PR head, and do not open a
/// new series or queue a new review. Escalated plans are left to the caller.
/// Approved rows also require the keep-approved kill switch (a moved PR head
/// still keeps the approval). Pending, AwaitingMergeApproval, and
/// ChangesRequested rebind only on the same PR head: a moved head is a new
/// editorial review of the document in the current series. Returns `None`
/// when the normal submission path must run.
pub(super) fn rebind_if_unchanged_plan_in_tx(
    tx: &Transaction<'_>,
    previous: &ProjectPlanRecord,
    submission: &Resubmission<'_>,
    delivery_fix_enabled: bool,
) -> Result<Option<proposal_apply::ApplyDecision>> {
    if !same_plan_entries(&previous.plan, submission.plan) {
        return Ok(None);
    }
    let same_head = previous.pr_head_sha == submission.context.pr_head_sha;
    match previous.review.status {
        ProjectPlanReviewStatus::Escalated => Ok(None),
        ProjectPlanReviewStatus::Approved => {
            if !keep_approved_entries_enabled(tx)? && !(delivery_fix_enabled && same_head) {
                return Ok(None);
            }
            let (superseded_note, decision_note) = if same_head {
                (
                    "replaced by an identical project plan resubmission on the same PR head",
                    "unchanged from approved plan on current PR head — no new editorial review queued",
                )
            } else {
                (
                    "replaced by a resubmission of the same approved project plan entries",
                    "entries unchanged from the approved plan — approval kept, no new editorial review queued",
                )
            };
            Ok(Some(rebind_current_review_in_tx(
                tx,
                previous,
                submission,
                superseded_note,
                decision_note,
            )?))
        }
        ProjectPlanReviewStatus::AwaitingMergeApproval
        | ProjectPlanReviewStatus::Pending
        | ProjectPlanReviewStatus::ChangesRequested => {
            if !delivery_fix_enabled || !same_head {
                return Ok(None);
            }
            let (superseded_note, decision_note) = match previous.review.status {
                ProjectPlanReviewStatus::AwaitingMergeApproval => (
                    "replaced by a resubmission of the same reviewed project plan entries",
                    "unchanged from reviewed plan — disclosures preserved for Merge signoff",
                ),
                ProjectPlanReviewStatus::Pending => (
                    "replaced by an identical project plan resubmission",
                    "unchanged from pending submission — existing editorial review remains active",
                ),
                ProjectPlanReviewStatus::ChangesRequested
                | ProjectPlanReviewStatus::Approved
                | ProjectPlanReviewStatus::Escalated => (
                    "replaced by a resubmission of the same project plan entries",
                    "unchanged plan entries — existing findings stand, no new editorial review queued",
                ),
            };
            Ok(Some(rebind_current_review_in_tx(
                tx,
                previous,
                submission,
                superseded_note,
                decision_note,
            )?))
        }
    }
}

/// Rebind the stored plan without changing its review state, history, or
/// series opener. Unchanged same-head resubmissions use this path so they
/// cannot spend a person-requested revision's reset. Disclosures stay bound
/// to the PR head a reviewer actually read.
pub(super) fn rebind_current_review_in_tx(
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
    let same_head = previous.pr_head_sha == submission.context.pr_head_sha;
    let mut disclosures: Option<ProjectPlanMergeDisclosures> = previous.review.merge_disclosures.clone();
    if let Some(disclosures) = disclosures.as_mut() {
        disclosures.proposal_id = submission.proposal_id.to_owned();
        if same_head {
            if let Some(url) = submission.context.pr_url.as_ref() {
                disclosures.reviewed_pr_url = url.clone();
            }
            if let Some(head) = submission.context.pr_head_sha.as_ref() {
                disclosures.reviewed_pr_head_sha = head.clone();
            }
        }
    }
    let disclosures_json = disclosures.as_ref().map(serde_json::to_string).transpose()?;
    let active_event_id = if previous.review.status == ProjectPlanReviewStatus::Pending {
        active_project_plan_review_event_in_tx(tx, design_task_id)?
    } else {
        None
    };
    tx.execute(
        "UPDATE project_plan_proposals
         SET proposal_id = ?2,
             submitted_execution_id = ?3,
             pr_url = ?4,
             pr_head_sha = ?5,
             merge_disclosures_json = COALESCE(?7, merge_disclosures_json),
             merge_approval_json = CASE
                 WHEN ?8 = 'awaiting_merge_approval' THEN NULL
                 ELSE merge_approval_json
             END,
             review_event_id = COALESCE(?9, review_event_id),
             updated_at = ?6
         WHERE design_task_id = ?1",
        params![
            design_task_id,
            submission.proposal_id,
            submission.execution_id,
            submission.context.pr_url,
            submission.context.pr_head_sha,
            submission.now,
            disclosures_json,
            previous.review.status.as_str(),
            active_event_id.as_deref(),
        ],
    )?;
    if let Some(event_id) = active_event_id.as_deref() {
        tx.execute(
            "UPDATE gatekeeper_events
             SET proposal_id = ?2,
                 execution_id = ?3
             WHERE id = ?1",
            params![event_id, submission.proposal_id, submission.execution_id],
        )?;
    }
    let updated = load_project_plan_in_tx(tx, design_task_id)?.unwrap_or_else(|| previous.clone());
    let reason = format_project_plan_decision_reason(&updated, Some(decision_note));
    Ok(proposal_apply::ApplyDecision::Applied(
        proposal_apply::ApplyOutcome::builder()
            .applied_ref(design_task_id.clone())
            .decision_reason(reason)
            .build(),
    ))
}
