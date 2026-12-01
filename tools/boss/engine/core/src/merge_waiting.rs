//! Continue the same approved head through the existing merge poller.

use super::{DirectMergeExecutor, MergeFailure, WaitingForChecks};
use crate::work::{GithubMergeIntentInsertInput, MergeIntentEnd, PendingMergeCheck, WorkDb};
use anyhow::Result;
use boss_execution_contracts::ExecutionPublisher;
use boss_observation_contracts::{
    OpenPrCiStatus, OpenPrMergeability, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};
use boss_protocol::{MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_NO_DECISION};

/// Pause after this many consecutive unclassified refusals on a waiting intent.
const UNCLASSIFIED_REFUSAL_LIMIT: i64 = 3;

fn github_merge_state_ready(status: &str) -> bool {
    matches!(status.to_ascii_uppercase().as_str(), "CLEAN" | "UNSTABLE" | "HAS_HOOKS")
}

/// Every poll includes active merge requests, including after an engine restart.
/// No timer, cached-readiness decision, or independent retry loop is needed.
pub async fn resume_waiting_merge(
    db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    executor: &dyn DirectMergeExecutor,
) {
    match resume(db, candidate, probe, executor).await {
        Ok(true) => {
            publisher
                .publish_work_item_changed(&candidate.product_id, &candidate.work_item_id, "waiting_merge_progress")
                .await
        }
        Ok(false) => {}
        Err(err) => tracing::warn!(?err, work_item_id = %candidate.work_item_id, "could not reconcile waiting merge"),
    }
}

async fn resume(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    probe: &PrLifecycleProbe,
    executor: &dyn DirectMergeExecutor,
) -> Result<bool> {
    let Some(intent) = db.active_merge_intent(&candidate.work_item_id, &candidate.pr_url)? else {
        return Ok(false);
    };
    if intent.reason.as_deref() != Some("waiting_for_checks") {
        return Ok(false);
    }
    if db.is_parked_or_assume_not(&candidate.work_item_id, "continue waiting merge") {
        return Ok(false);
    }
    let PrLifecycleState::Open(open) = &probe.state else {
        return Ok(false);
    };
    let pause = |detail: String| {
        db.end_merge_intent(
            &intent.id,
            &MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_NO_DECISION,
                detail: Some(detail),
                decided_head_sha: probe.head_ref_oid.clone(),
            },
        )
    };
    if open.mergeability == OpenPrMergeability::Conflict {
        return pause("Merge paused: resolve the PR conflicts, then merge again.".into());
    }
    if matches!(open.ci, OpenPrCiStatus::Failing { .. }) {
        return pause("Merge paused: required checks failed. Fix them, then merge again.".into());
    }
    if matches!(probe.review, PrReviewState::ChangesRequested { .. }) {
        return pause("Merge paused: address the requested review changes, then merge again.".into());
    }
    let Some(head) = probe.head_ref_oid.as_deref().filter(|head| !head.is_empty()) else {
        return Ok(false);
    };
    if intent.approved_head_sha.as_deref() != Some(head) {
        return pause("Merge paused: the PR changed. Review the new commits, then merge again.".into());
    }
    if open.mergeability != OpenPrMergeability::Clean || open.ci != OpenPrCiStatus::Clean {
        return Ok(false);
    }
    // GitHub's mergeStateStatus can stay BLOCKED/UNKNOWN for a short time
    // after required checks turn green. Wait for a ready state before merging.
    if !github_merge_state_ready(&probe.raw_merge_state_status) {
        return Ok(false);
    }
    // Once accepted by GitHub, its submission record owns subsequent probes.
    if db
        .get_active_github_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
        .is_some()
    {
        return Ok(false);
    }
    // Recheck the durable approval immediately before the external side effect.
    if db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
        .as_ref()
        .map(|i| &i.id)
        != Some(&intent.id)
    {
        return Ok(false);
    }
    match executor.execute_matching_head(&candidate.pr_url, Some(head)).await {
        Ok(success) => {
            if db
                .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
                .as_ref()
                .map(|i| &i.id)
                != Some(&intent.id)
            {
                db.record_unrecorded_merge_disarm(&candidate.work_item_id, &candidate.pr_url, &success.head_sha, None)?;
                return Ok(true);
            }
            db.record_github_merge_intent(
                GithubMergeIntentInsertInput::builder()
                    .work_item_id(&candidate.work_item_id)
                    .pr_url(&candidate.pr_url)
                    .head_sha(success.head_sha)
                    .build(),
                &boss_engine_storage_values::merge_queue_section::queued_no_position_detail(),
            )?;
            Ok(true)
        }
        // The poller saw checks pass and a ready merge state, but GitHub's
        // merge command still reported pending required checks.
        Err(err) if err.is::<WaitingForChecks>() => {
            pause("Merge paused: GitHub still reports pending checks after they passed. Check the PR on GitHub, then merge again.".into())
        }
        Err(err)
            if matches!(
                err.downcast_ref::<MergeFailure>(),
                Some(
                    MergeFailure::Conflict
                        | MergeFailure::Closed
                        | MergeFailure::Permission
                        | MergeFailure::HeadChanged
                        | MergeFailure::BranchRules
                        | MergeFailure::PushRestriction { .. }
                        | MergeFailure::BehindBase
                        | MergeFailure::MergeMethodNotAllowed
                        | MergeFailure::Draft
                        | MergeFailure::ReviewRequired
                        | MergeFailure::ChangesRequested
                        | MergeFailure::FailedChecks
                )
            ) =>
        {
            pause(format!("Merge paused: {err}"))
        }
        Err(err) => {
            if db.note_waiting_merge_unclassified_refusal(&intent.id)? >= UNCLASSIFIED_REFUSAL_LIMIT {
                return pause(
                    "Merge paused: GitHub kept refusing this merge. Check the PR on GitHub, then merge again.".into(),
                );
            }
            tracing::warn!(?err, "temporary merge failure; keeping approved request active");
            Ok(false)
        }
    }
}

#[cfg(test)]
#[path = "merge_waiting_tests.rs"]
mod tests;
