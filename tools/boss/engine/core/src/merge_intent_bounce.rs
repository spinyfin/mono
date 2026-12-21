//! Thin orchestration of persisted publication evidence and current-head review.
use super::*;
use boss_protocol::{MergeHeadBounce, MergeHeadBounceReason, ReviewBatchPhase, ReviewBatchStatus, TaskStatus};

const HEAD_BOUNCE_CLASSIFY_MAX_ATTEMPTS: i64 = 4;

pub(super) struct ReconcileInput<'a> {
    pub task: &'a Task,
    pub head: &'a str,
    pub allows_settle: bool,
}

pub(super) enum ReconcileOutcome {
    /// Bounce handling does not apply (or made no changes); continue settling.
    NotApplicable,
    /// Bounce attached an already-completed full pair review and held the
    /// intent as `awaiting_delta_review`; reload the intent and continue
    /// settling in the same pass so the completed verdict can proceed without
    /// waiting for another poll or review event. Returned only when
    /// `SettleOptions::review_wakeup` is on.
    ContinueWithCompletedReview,
    /// Bounce produced a settled outcome for this pass.
    Settled(Settled),
}

pub(super) async fn reconcile(
    db: &WorkDb,
    intent: &MergeIntent,
    input: ReconcileInput<'_>,
    review: &dyn boss_engine_merge_intent_review::RepairReview,
    dispatcher: &dyn DeltaReviewDispatcher,
    options: SettleOptions,
) -> anyhow::Result<ReconcileOutcome> {
    let ReconcileInput {
        task,
        head,
        allows_settle,
    } = input;
    let Some(approved) = intent.approved_head_sha.as_deref().filter(|approved| *approved != head) else {
        return Ok(ReconcileOutcome::NotApplicable);
    };
    let waiting_for_review_fix = intent.reason.as_deref() == Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX);
    if (intent.reason.is_some()
        && !(intent.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
            && intent.decided_head_sha.as_deref() != Some(head))
        && !(options.keep_minor_review_fix && waiting_for_review_fix))
        || db.merge_intent_repair_pending(intent)?
    {
        return Ok(ReconcileOutcome::NotApplicable);
    }
    if db.merge_intent_remediation(intent)?.fix_owed {
        return Ok(ReconcileOutcome::NotApplicable);
    }
    let automatic = db.merge_bounce_has_automatic_chain(intent, head)?;
    if automatic && !automatic_bounce_ready(task) {
        return Ok(ReconcileOutcome::NotApplicable);
    }
    let awaiting_delta = intent.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW);
    if !automatic {
        if db.merge_intent_review_fix_head_accounted(intent, head)?
            || db.merge_bounce_has_legacy_receipt(intent, head)?
            || db.merge_bounce_falls_back_to_attempt_receipt(intent, head)?
        {
            return Ok(ReconcileOutcome::NotApplicable);
        }
        if !allows_settle && !awaiting_delta {
            return Ok(ReconcileOutcome::NotApplicable);
        }
    }
    let Some(reason) = (if let Some(bounce) = intent.head_bounce.as_ref().filter(|bounce| bounce.current_head == head) {
        Some(bounce.reason)
    } else if automatic {
        classify_automatic_head(db, intent, head, approved, review).await?
    } else {
        Some(MergeHeadBounceReason::HumanOrUnknownChanges)
    }) else {
        return Ok(ReconcileOutcome::NotApplicable);
    };
    let bounce = MergeHeadBounce {
        approved_head: approved.into(),
        current_head: head.into(),
        reason,
    };
    let bounce_changed = if intent.head_bounce.as_ref() == Some(&bounce) {
        false
    } else if db.record_merge_head_bounce(&intent.id, &bounce)? {
        true
    } else {
        return Ok(ReconcileOutcome::NotApplicable);
    };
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
        return Ok(ReconcileOutcome::Settled(Settled::Ended(end)));
    }
    // Keep the existing scope and explicit-owner-decision check. Full review
    // is still required even when that comparison calls the repair equivalent.
    // Review-fix holds keep their stricter significance gate first so
    // significant fixes still end for owner review while minor fixes re-review.
    let assessment = if waiting_for_review_fix {
        continuation::assess_review_fix(db, intent, head, review).await?
    } else {
        continuation::assess(
            db,
            intent,
            head,
            review,
            Some(dispatcher),
            options.repair_return_to_ready,
        )
        .await?
    };
    let mut progress = bounce_changed;
    if assessment == continuation::Assessment::Approved {
        if already_completed_full_pair_review(db, intent, head)? {
            if let Some(batch) = db.review_batch_for_target(&intent.work_item_id, ReviewBatchPhase::PreMerge, head)? {
                db.record_merge_intent_delta_review_batch(&intent.id, head, &batch.id)?;
            }
            if !(awaiting_delta && intent.decided_head_sha.as_deref() == Some(head)) {
                let _ = db.hold_merge_intent_for_delta_review(&intent.id, head)?;
            }
            if options.review_wakeup {
                return Ok(ReconcileOutcome::ContinueWithCompletedReview);
            }
            return Ok(ReconcileOutcome::Settled(Settled::ReviewProgress));
        } else if continuation::dispatch_delta_review_for_head(db, intent, head, dispatcher).await?
            != continuation::Assessment::Unchanged
        {
            progress = true;
        }
    } else if assessment != continuation::Assessment::Unchanged {
        progress = true;
    }
    if progress {
        Ok(ReconcileOutcome::Settled(Settled::ReviewProgress))
    } else {
        Ok(ReconcileOutcome::NotApplicable)
    }
}

pub(super) fn automatic_bounce_ready(task: &Task) -> bool {
    task.status == TaskStatus::InReview
        && task.blocked_reason.is_none()
        && task.operator_question.is_none()
        && task.ci_required_state.as_deref() == Some("success")
}

async fn classify_automatic_head(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    approved: &str,
    review: &dyn boss_engine_merge_intent_review::RepairReview,
) -> anyhow::Result<Option<MergeHeadBounceReason>> {
    if db.merge_bounce_classify_exhausted(&intent.id, head)? {
        db.clear_merge_bounce_classify(&intent.id, head)?;
        return Ok(Some(MergeHeadBounceReason::AutomaticFixesChangedReviewedHead));
    }
    if !db.merge_bounce_classify_due(&intent.id, head)? {
        return Ok(None);
    }
    match review.classify_head_change(&intent.pr_url, approved, head).await {
        Ok(reason) => {
            db.clear_merge_bounce_classify(&intent.id, head)?;
            Ok(Some(reason))
        }
        Err(err) => {
            let attempts = db.record_merge_bounce_classify_failure(&intent.id, head, &err.to_string())?;
            tracing::warn!(
                intent_id = %intent.id,
                %head,
                attempts,
                ?err,
                "merge bounce: waiting for pinned ancestry evidence"
            );
            if attempts >= HEAD_BOUNCE_CLASSIFY_MAX_ATTEMPTS {
                db.clear_merge_bounce_classify(&intent.id, head)?;
                Ok(Some(MergeHeadBounceReason::AutomaticFixesChangedReviewedHead))
            } else {
                Ok(None)
            }
        }
    }
}

fn already_completed_full_pair_review(db: &WorkDb, intent: &MergeIntent, head: &str) -> anyhow::Result<bool> {
    match db.merge_intent_delta_review_status(intent, head)? {
        MergeIntentDeltaReviewStatus::CompletedClean { .. }
        | MergeIntentDeltaReviewStatus::CompletedWithFindings { .. } => return Ok(true),
        MergeIntentDeltaReviewStatus::InFlight { .. } => return Ok(false),
        MergeIntentDeltaReviewStatus::Failed { .. } | MergeIntentDeltaReviewStatus::NotDispatched => {}
    }
    let Some(batch) = db.review_batch_for_target(&intent.work_item_id, ReviewBatchPhase::PreMerge, head)? else {
        return Ok(false);
    };
    Ok(batch.status == ReviewBatchStatus::Completed && !batch.single_reviewer)
}
