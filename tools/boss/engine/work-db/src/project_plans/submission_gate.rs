//! Refusals for project plans that must not enter editorial review.
//!
//! A refused submission leaves the stored plan and its review round untouched,
//! so neither case below can spend the round budget or reach the owner.

use boss_protocol::{ProjectPlan, ProjectPlanRecord, ProjectPlanReviewStatus};

/// Why this submission must be refused, or `None` to let it enter review.
///
/// `pr_url` and `pr_head_sha` describe the design doc PR as it is now.
pub(super) fn refusal(
    pr_url: Option<&str>,
    pr_head_sha: Option<&str>,
    plan: &ProjectPlan,
    previous: Option<&ProjectPlanRecord>,
) -> Option<String> {
    if pr_url.is_none() {
        return Some(format!(
            "The project plan was not accepted and no review round was used: this design task has no \
             pull request, so the reviewer cannot read the design doc. Push the design doc, open its PR, \
             report it with `{boss} propose pr-created --url <PR URL>`, then resubmit the plan.",
            boss = boss_engine_worker_bin::WORKER_BOSS_INVOCATION
        ));
    }
    let previous = previous?;
    let findings = &previous.review.findings;
    // Notes and confidence are commentary: rewording them addresses nothing.
    let unchanged = previous.review.status == ProjectPlanReviewStatus::ChangesRequested
        && !findings.is_empty()
        && previous.plan.entries == plan.entries
        && previous.plan.edges == plan.edges
        && previous.plan.merge_order_hints == plan.merge_order_hints
        && previous.pr_head_sha.as_deref() == pr_head_sha;
    if !unchanged {
        return None;
    }
    let listed = findings
        .iter()
        .enumerate()
        .map(|(index, finding)| format!("{}. {finding}", index + 1))
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!(
        "The project plan was not accepted and no review round was used: none of the outstanding review \
         findings were addressed. The plan entries, edges and merge order are the same as last reviewed, \
         and the design doc PR head has not changed. Change the plan, or push a change to the design doc, \
         before resubmitting. Outstanding findings:\n{listed}"
    ))
}
