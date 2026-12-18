//! Thin orchestration of persisted publication evidence and current-head review.
use super::*;
use boss_protocol::{MergeHeadBounce, MergeHeadBounceReason};

pub(super) async fn reconcile(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    review: &dyn boss_engine_merge_intent_review::RepairReview,
    dispatcher: &dyn DeltaReviewDispatcher,
    options: SettleOptions,
    allows_settle: bool,
) -> anyhow::Result<Option<Settled>> {
    let Some(approved) = intent.approved_head_sha.as_deref().filter(|approved| *approved != head) else {
        return Ok(None);
    };
    if (intent.reason.is_some()
        && !(intent.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
            && intent.decided_head_sha.as_deref() != Some(head)))
        || db.merge_intent_repair_pending(intent)?
    {
        return Ok(None);
    }
    let automatic = db.merge_bounce_has_automatic_chain(intent, head)?;
    if !automatic && (!allows_settle || db.merge_bounce_has_legacy_receipt(intent, head)?) {
        return Ok(None);
    }
    let reason = if let Some(bounce) = intent.head_bounce.as_ref().filter(|bounce| bounce.current_head == head) {
        bounce.reason
    } else if automatic {
        match review.classify_head_change(&intent.pr_url, approved, head).await {
            Ok(reason) => reason,
            Err(err) => {
                tracing::warn!(intent_id = %intent.id, %head, ?err, "merge bounce: waiting for pinned ancestry evidence");
                return Ok(Some(Settled::ReviewProgress));
            }
        }
    } else {
        MergeHeadBounceReason::HumanOrUnknownChanges
    };
    let bounce = MergeHeadBounce {
        approved_head: approved.into(),
        current_head: head.into(),
        reason,
    };
    if !db.record_merge_head_bounce(&intent.id, &bounce)? {
        return Ok(Some(Settled::ReviewProgress));
    }
    if reason == MergeHeadBounceReason::HumanOrUnknownChanges {
        let mut detail = bounce.explanation();
        if let Some(gap) = db.merge_intent_repair_evidence_gap(intent, head)? {
            detail.push('\n');
            detail.push_str(&gap.sentence(head));
        }
        detail.push_str("\nDecide whether these changes should be included, then request the merge again.");
        let end = MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION,
            detail: Some(detail),
            decided_head_sha: Some(head.into()),
        };
        db.end_merge_intent(&intent.id, &end)?;
        return Ok(Some(Settled::Ended(end)));
    }
    // Keep the existing scope and explicit-owner-decision check. Full review
    // is still required even when that comparison calls the repair equivalent.
    let assessment = continuation::assess(
        db,
        intent,
        head,
        review,
        Some(dispatcher),
        options.repair_return_to_ready,
    )
    .await?;
    if assessment == continuation::Assessment::Approved {
        continuation::dispatch_delta_review_for_head(db, intent, head, dispatcher).await?;
    }
    Ok(Some(Settled::ReviewProgress))
}
