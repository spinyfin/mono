use super::*;
use boss_engine_merge_intent_review::{Decision, RepairReview, ReviewFixContext};

pub(super) async fn assess(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    review: &dyn RepairReview,
) -> anyhow::Result<bool> {
    if intent.decided_head_sha.as_deref() == Some(head) {
        return Ok(true);
    }
    let Some(attempt) = db.claim_merge_repair_review(&intent.id, head)? else {
        return Ok(false);
    };
    if attempt > 3 {
        db.end_merge_intent(
            &intent.id,
            &MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_NO_DECISION,
                detail: Some("Review before merging: repair review did not finish after three attempts.".into()),
                decided_head_sha: Some(head.into()),
            },
        )?;
        return Ok(false);
    }
    let approved = intent.approved_head_sha.as_deref().expect("approved head checked");
    let detail = match review.assess(&intent.pr_url, approved, head).await {
        Ok(Decision::Equivalent(detail)) => return db.record_merge_intent_review(&intent.id, head, &detail),
        Ok(Decision::StructuredNeedsReview(review)) => {
            db.end_merge_intent_after_structured_review(&intent.id, head, &review)?;
            return Ok(false);
        }
        Ok(Decision::NeedsReview(detail)) => {
            db.end_merge_intent_after_review(&intent.id, head, &detail)?;
            return Ok(false);
        }
        Err(err) => {
            db.record_merge_repair_review_failure(&intent.id, head, "transient", &err.to_string())?;
            if attempt < 3 {
                return Ok(false);
            }
            format!("repair review failed three times: {err}")
        }
    };
    db.end_merge_intent(
        &intent.id,
        &MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: MERGE_INTENT_REASON_NO_DECISION,
            detail: Some(format!("Review before merging: {detail}")),
            decided_head_sha: Some(head.to_owned()),
        },
    )?;
    Ok(false)
}

/// Assess whether an automatic PR review-finding revision's cumulative diff
/// against `intent.approved_head_sha` is minor enough to continue the human's
/// merge request. Always fails closed on missing finding scope, significant
/// changes, unclassifiable output, or exhausted transient retries.
pub(super) async fn assess_review_fix(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    review: &dyn RepairReview,
) -> anyhow::Result<bool> {
    if intent.decided_head_sha.as_deref() == Some(head)
        && intent.reason.as_deref() != Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX)
    {
        return Ok(true);
    }
    let Some(attempt) = db.claim_merge_repair_review(&intent.id, head)? else {
        return Ok(false);
    };
    if attempt > 3 {
        db.end_merge_intent(
            &intent.id,
            &MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: MERGE_INTENT_REASON_NO_DECISION,
                detail: Some(
                    "Review before merging: significance review of the review fix did not finish after three attempts."
                        .into(),
                ),
                decided_head_sha: Some(head.into()),
            },
        )?;
        return Ok(false);
    }
    let approved = intent.approved_head_sha.as_deref().expect("approved head checked");
    let revision_count = db.merge_intent_revision_generation(&intent.work_item_id)?;
    let stored_ctx = db.merge_intent_review_fix_context(intent)?;
    let context = ReviewFixContext {
        finding_files: stored_ctx.finding_files,
        finding_summaries: stored_ctx.finding_summaries,
    };
    let result = review.assess_review_fix(&intent.pr_url, approved, head, &context).await;
    if db.merge_intent_revision_generation(&intent.work_item_id)? != revision_count
        || db.merge_intent_repair_pending(intent)?
    {
        return Ok(false);
    }
    let detail = match result {
        Ok(Decision::Equivalent(summary)) => {
            return db.record_merge_intent_review_fix_continued(&intent.id, head, &summary, revision_count);
        }
        Ok(Decision::StructuredNeedsReview(review)) => {
            db.end_merge_intent_after_structured_review_fix(&intent.id, head, &review)?;
            return Ok(false);
        }
        Ok(Decision::NeedsReview(detail)) => {
            let mut fallback = boss_protocol::MergeRepairReview::fallback(detail);
            fallback.summary = "The review fix needs your review before merging.".into();
            db.end_merge_intent_after_structured_review_fix(&intent.id, head, &fallback)?;
            return Ok(false);
        }
        Err(err) => {
            db.record_merge_repair_review_failure(&intent.id, head, "transient", &err.to_string())?;
            if attempt < 3 {
                return Ok(false);
            }
            format!("significance review of the review fix failed three times: {err}")
        }
    };
    db.end_merge_intent(
        &intent.id,
        &MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: MERGE_INTENT_REASON_NO_DECISION,
            detail: Some(format!("Review before merging: {detail}")),
            decided_head_sha: Some(head.to_owned()),
        },
    )?;
    Ok(false)
}
