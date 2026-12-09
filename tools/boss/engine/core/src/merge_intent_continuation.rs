use super::*;
use boss_engine_merge_intent_review::{Decision, RepairReview};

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
