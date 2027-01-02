//! Pure merge admission shared by the executor and phone card projection.
use boss_protocol::{DesignPlanMergeSignoffState, Task, TaskStatus};
use boss_protocol_client::v1::MergeRefusalReason;
#[derive(Clone, Copy)]
pub enum QueueGate {
    Clear,
    Withdrawing,
    OtherPullRequest,
}

/// Immutable inputs collected by the caller; this crate has no storage dependency.
pub struct MergeGateFacts<'a> {
    pub merge_mechanism: Option<&'a str>,
    pub auto_pr_maintenance_enabled: bool,
    pub open_revisions: Option<&'a [boss_protocol::OpenMergeRevision]>,
    pub retry_conflict_revision: Option<&'a str>,
    pub queue: QueueGate,
}

use boss_engine_storage_values::merge_mechanism::MergeMechanism;

pub const AUTO_PR_MAINTENANCE_DISABLED_MESSAGE: &str =
    "Automatic PR repairs are turned off for this product; resolve the PR conflicts on GitHub before merging.";

/// Whether a merge press should retry conflict repair for the current PR state.
pub fn has_known_merge_conflict(task: &Task) -> bool {
    (task.status == TaskStatus::Blocked
        && task.blocked_reason.as_deref() == Some("merge_conflict")
        && task.pr_mergeable_state.as_deref() != Some("mergeable"))
        || (task.status == TaskStatus::InReview && task.pr_mergeable_state.as_deref() == Some("conflicting"))
}

pub fn evaluate_merge_gates(
    task: &Task,
    facts: &MergeGateFacts<'_>,
    pr_head_sha: Option<&str>,
    phone: bool,
    phone_design_plan_consent: bool,
    enforce_ci_budget: bool,
    confirmed_revisions: &[boss_protocol::OpenMergeRevision],
) -> Result<MergeMechanism, (MergeRefusalReason, String)> {
    if task.is_parked() {
        return Err((
            MergeRefusalReason::Parked,
            "Unpark this item before merging.".to_owned(),
        ));
    }
    let Some(pr_url) = task.pr_url.as_deref().map(str::trim).filter(|url| !url.is_empty()) else {
        return Err((
            MergeRefusalReason::NoPullRequest,
            "This card has no PR to merge; wait for a PR to be created.".to_owned(),
        ));
    };
    if task.review_required_state.as_deref() == Some("changes_requested")
        || (task.status == TaskStatus::Blocked && task.blocked_reason.as_deref() == Some("changes_requested"))
    {
        return Err((
            MergeRefusalReason::ChangesRequested,
            "Address the requested review changes before merging.".to_owned(),
        ));
    }
    if task.status == TaskStatus::Blocked && task.blocked_reason.as_deref() == Some("awaiting_operator_answer") {
        return Err((
            MergeRefusalReason::OpenQuestion,
            "Answer the open question on this item before merging.".to_owned(),
        ));
    }
    let has_conflict = has_known_merge_conflict(task);
    let is_conflict_blocked = task.status == TaskStatus::Blocked && has_conflict;
    let is_ci_blocked = task.status == TaskStatus::Blocked
        && matches!(
            task.blocked_reason.as_deref(),
            Some("ci_failure" | "ci_failure_exhausted")
        );
    if task.status != TaskStatus::InReview && !is_conflict_blocked && !is_ci_blocked {
        let (reason, message) = match (task.status == TaskStatus::Blocked, task.blocked_reason.as_deref()) {
            (true, Some("question_dismissed")) => (
                MergeRefusalReason::NotInReview,
                "This item’s question was dismissed; start it again or move it back to Review before merging.",
            ),
            (true, Some("review_feedback")) => (
                MergeRefusalReason::ReviewFindings,
                "Address the open review findings before merging.",
            ),
            (true, Some("deletion_signoff")) => (
                MergeRefusalReason::DeletionSignoff,
                "Sign off on the flagged file deletions before merging.",
            ),
            (true, Some("dependency")) => (
                MergeRefusalReason::PrerequisitePending,
                "Wait for this item’s prerequisite work to finish before merging.",
            ),
            _ => (
                MergeRefusalReason::NotInReview,
                "This PR is not ready for review; wait until it returns to Review before merging.",
            ),
        };
        return Err((reason, message.to_owned()));
    }
    if let Some(signoff) = task.design_plan_signoff.as_deref() {
        if signoff.blocks_merge {
            let fallback = match signoff.state {
                DesignPlanMergeSignoffState::StaleHead => {
                    "This design’s plan is being re-checked on the new commit; wait for the review to finish before merging."
                }
                _ => "Wait for this design’s implementation plan review to finish before merging.",
            };
            let msg = signoff
                .merge_blocked_reason
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(fallback);
            return Err((MergeRefusalReason::PlanApprovalRequired, msg.to_owned()));
        }
        if phone && signoff.state == DesignPlanMergeSignoffState::StaleHead {
            return Err((
                MergeRefusalReason::PlanApprovalRequired,
                "This design’s plan is being re-checked on the new commit; wait for the review to finish before merging."
                    .to_owned(),
            ));
        }
        if phone && signoff.state == DesignPlanMergeSignoffState::PendingMerge && !phone_design_plan_consent {
            return Err((
                MergeRefusalReason::PlanApprovalRequired,
                "This iPhone app did not include the plan disclosures. Update Boss, then review and approve them before merging."
                    .to_owned(),
            ));
        }
    }
    let retry = facts.retry_conflict_revision.filter(|_| has_conflict);
    let unconfirmed = facts.open_revisions.map_or_else(
        || {
            task.has_in_progress_revision
                || task
                    .navigator
                    .as_deref()
                    .and_then(|nav| nav.root.as_ref())
                    .is_some_and(|root| root.revisions.open > 0)
        },
        |revisions| {
            revisions
                .iter()
                .any(|r| Some(r.id.as_str()) != retry && !confirmed_revisions.contains(r))
        },
    );
    if unconfirmed {
        return Err((
            MergeRefusalReason::OpenRevisions,
            "Wait for open revisions on this item to finish before merging.".to_owned(),
        ));
    }
    let mechanism = MergeMechanism::parse(facts.merge_mechanism).map_err(|_| {
        (
            MergeRefusalReason::MergeMechanismUnavailable,
            "This PR could not be prepared for merging; check the product’s merge settings.".to_owned(),
        )
    })?;
    if matches!(mechanism, MergeMechanism::TrunkQueue { .. }) && boss_pr_reference::parse_pr_url_parts(pr_url).is_none()
    {
        return Err((
            MergeRefusalReason::NoPullRequest,
            "This card has an invalid PR link; correct it before merging.".to_owned(),
        ));
    }
    if matches!(facts.queue, QueueGate::OtherPullRequest) {
        return Err((
            MergeRefusalReason::QueueWithdrawalPending,
            "Another PR still has a merge request on this card; cancel that request before merging this PR.".to_owned(),
        ));
    }
    if matches!(facts.queue, QueueGate::Withdrawing) {
        return Err((
            MergeRefusalReason::QueueWithdrawalPending,
            "This PR is still leaving the merge queue; try again shortly.".to_owned(),
        ));
    }
    if has_conflict && !facts.auto_pr_maintenance_enabled {
        return Err((
            MergeRefusalReason::ConflictMaintenanceDisabled,
            AUTO_PR_MAINTENANCE_DISABLED_MESSAGE.to_owned(),
        ));
    }
    if enforce_ci_budget
        && task.status == TaskStatus::InReview
        && task.ci_required_state.as_deref() == Some("fail")
        && task
            .merge_intent
            .as_ref()
            .is_some_and(|intent| !intent.is_active() && intent.is_ci_budget_exhausted())
    {
        return Err((
            MergeRefusalReason::ChecksFailing,
            "Automatic CI repairs reached their limit and required checks still fail; fix the failing checks before merging."
                .to_owned(),
        ));
    }
    if phone && pr_head_sha.is_none_or(|sha| sha.trim().is_empty()) {
        return Err((
            MergeRefusalReason::HeadUnknown,
            "Boss has not observed this pull request’s current commit yet; wait a moment and try again.".to_owned(),
        ));
    }
    Ok(mechanism)
}
