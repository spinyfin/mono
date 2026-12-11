use super::*;
use boss_engine_merge_intent_review::{Decision, RepairReview, ReviewFixContext};

pub(super) async fn assess(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    review: &dyn RepairReview,
) -> anyhow::Result<bool> {
    assess_comparison(db, intent, head, review, ReviewKind::Repair).await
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
    assess_comparison(db, intent, head, review, ReviewKind::ReviewFix).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReviewKind {
    Repair,
    ReviewFix,
}

impl ReviewKind {
    fn label(self) -> &'static str {
        match self {
            Self::Repair => "repair review",
            Self::ReviewFix => "significance review of the review fix",
        }
    }
}

async fn assess_comparison(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    review: &dyn RepairReview,
    kind: ReviewKind,
) -> anyhow::Result<bool> {
    if intent.decided_head_sha.as_deref() == Some(head)
        && (kind == ReviewKind::Repair || intent.reason.as_deref() != Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX))
    {
        return Ok(true);
    }
    let Some(attempt) = db.claim_merge_repair_review(&intent.id, head)? else {
        return Ok(false);
    };
    if attempt > 3 {
        return end_without_decision(
            db,
            intent,
            head,
            format!("{} did not finish after three attempts.", kind.label()),
        );
    }
    let approved = intent.approved_head_sha.as_deref().expect("approved head checked");
    let (result, revision_count) = match kind {
        ReviewKind::Repair => (review.assess(&intent.pr_url, approved, head).await, None),
        ReviewKind::ReviewFix => {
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
            (result, Some(revision_count))
        }
    };
    match result {
        Ok(Decision::Equivalent(summary)) => match revision_count {
            Some(generation) => db.record_merge_intent_review_fix_continued(&intent.id, head, &summary, generation),
            None => db.record_merge_intent_review(&intent.id, head, &summary),
        },
        Ok(Decision::StructuredNeedsReview(review)) => {
            match kind {
                ReviewKind::Repair => db.end_merge_intent_after_structured_review(&intent.id, head, &review)?,
                ReviewKind::ReviewFix => db.end_merge_intent_after_structured_review_fix(&intent.id, head, &review)?,
            };
            Ok(false)
        }
        Ok(Decision::NeedsReview(detail)) => {
            match kind {
                ReviewKind::Repair => db.end_merge_intent_after_review(&intent.id, head, &detail)?,
                ReviewKind::ReviewFix => {
                    let mut fallback = boss_protocol::MergeRepairReview::fallback(detail);
                    fallback.summary = "The review fix needs your review before merging.".into();
                    db.end_merge_intent_after_structured_review_fix(&intent.id, head, &fallback)?;
                }
            };
            Ok(false)
        }
        Err(err) => {
            db.record_merge_repair_review_failure(&intent.id, head, "transient", &err.to_string())?;
            if attempt < 3 {
                return Ok(false);
            }
            end_without_decision(db, intent, head, format!("{} failed three times: {err}", kind.label()))
        }
    }
}

fn end_without_decision(db: &WorkDb, intent: &MergeIntent, head: &str, detail: String) -> anyhow::Result<bool> {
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
