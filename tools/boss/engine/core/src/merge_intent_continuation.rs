use super::*;
use crate::merge_when_ready::{MergeFailure, WaitingForChecks};

/// Invoked by the existing clean-probe event after repair and review settle.
/// No sweep or click retry owns a separate copy of the owner's intent.
pub(super) async fn submit(
    db: &WorkDb,
    candidate: &PendingMergeCheck,
    intent: &MergeIntent,
    head: &str,
    executor: &dyn DirectMergeExecutor,
) -> anyhow::Result<()> {
    if db
        .active_merge_intent(&candidate.work_item_id, &candidate.pr_url)?
        .is_none_or(|active| active.id != intent.id)
    {
        return Ok(());
    }
    match executor.execute_matching_head(&candidate.pr_url, Some(head)).await {
        Ok(success) => {
            match db.record_merge_intent_continuation(intent, &success.head_sha) {
                Ok(true) => {
                    tracing::info!(
                        work_item_id = %candidate.work_item_id,
                        pr_url = %candidate.pr_url,
                        intent_id = %intent.id,
                        head_sha = %success.head_sha,
                        "merge intent: repaired PR automatically resubmitted"
                    );
                }
                result => {
                    // Includes a cancelled or superseded request, or a DB write
                    // failure after GitHub accepted. Drain through the existing
                    // durable disarm path, which protects newer requests too.
                    db.record_unrecorded_merge_disarm(
                        &candidate.work_item_id,
                        &candidate.pr_url,
                        &success.head_sha,
                        None,
                    )?;
                    result?;
                }
            }
        }
        Err(err) if err.is::<WaitingForChecks>() => {}
        Err(err)
            if matches!(
                err.downcast_ref::<MergeFailure>(),
                Some(
                    MergeFailure::Conflict
                        | MergeFailure::BehindBase
                        | MergeFailure::HeadChanged
                        | MergeFailure::FailedChecks
                )
            ) =>
        {
            // The PR raced this observation. Let its next observation drive
            // the existing conflict/CI producer; the request still stands.
            tracing::info!(?err, pr_url = %candidate.pr_url, "merge intent: PR needs further repair");
        }
        Err(err)
            if matches!(
                err.downcast_ref::<MergeFailure>(),
                Some(
                    MergeFailure::ChangesRequested
                        | MergeFailure::ReviewRequired
                        | MergeFailure::Permission
                        | MergeFailure::BranchRules
                        | MergeFailure::PushRestriction { .. }
                        | MergeFailure::MergeMethodNotAllowed
                        | MergeFailure::Draft
                        | MergeFailure::Closed
                )
            ) =>
        {
            db.end_merge_intent(
                &intent.id,
                &MergeIntentEnd {
                    status: MERGE_INTENT_NEEDS_REVIEW,
                    reason: MERGE_INTENT_REASON_NO_DECISION,
                    detail: Some(format!("Merge paused: {err}")),
                    decided_head_sha: Some(head.to_owned()),
                },
            )?;
        }
        Err(err) => {
            tracing::warn!(?err, pr_url = %candidate.pr_url, "merge intent: temporary submission failure; request retained")
        }
    }
    Ok(())
}
