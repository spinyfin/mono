use super::*;
use crate::work::merge_intent_decision::MergeDecisionCause;
use boss_engine_merge_intent_review::{
    AssessmentKind, Decision, RepairReview, RepairReviewContext, ReviewFixContext, ReviewRunState, TransientFailure,
};
use boss_protocol::{MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, MERGE_INTENT_REASON_AWAITING_OWNER_DECISION};
use boss_work_db::ReviewBatchDispatch;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Assessment {
    Approved,
    Progress,
    Unchanged,
}

pub(super) async fn assess(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    review: &dyn RepairReview,
    delta_review: Option<&dyn DeltaReviewDispatcher>,
    options: RemediationSettleOptions,
) -> anyhow::Result<Assessment> {
    assess_comparison(db, intent, head, review, delta_review, ReviewKind::Repair, options).await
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
) -> anyhow::Result<Assessment> {
    assess_comparison(
        db,
        intent,
        head,
        review,
        None,
        ReviewKind::ReviewFix,
        RemediationSettleOptions {
            settle: SettleOptions::default(),
            remediation_diff_review: false,
            broken_main_test_exception: false,
            broken_main_probe: None,
        },
    )
    .await
}

/// Hold `intent` in `awaiting_delta_review` and dispatch the normal AI reviewer
/// pair on `head` (retrying on subsequent probes if admission defers or errors).
pub(super) async fn dispatch_delta_review_for_head(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    dispatcher: &dyn DeltaReviewDispatcher,
) -> anyhow::Result<Assessment> {
    if !db.merge_intent_delta_dispatch_due(&intent.id, head)? {
        return Ok(Assessment::Unchanged);
    }
    if !(intent.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
        && intent.decided_head_sha.as_deref() == Some(head))
        && !db.hold_merge_intent_for_delta_review(&intent.id, head)?
    {
        return Ok(Assessment::Unchanged);
    }
    match dispatcher
        .dispatch_delta_review(db, &intent.work_item_id, &intent.pr_url, head)
        .await
    {
        Ok(ReviewBatchDispatch::ExistingBatch { batch, .. }) => {
            if let Some(exc) = db.awaiting_broken_main_test_exception(&intent.id, head)?
                && boss_work_db::broken_main_test_exception::batch_predates_exception(&batch.created_at, exc.created_at)
            {
                // This batch started before the exception was recorded and was
                // never prompted with the exception checklist. Wait for it and
                // its executions to become terminal so a new generation can run.
                return Ok(Assessment::Unchanged);
            }
            db.record_merge_intent_delta_review_batch(&intent.id, head, &batch.id)?;
            return Ok(Assessment::Unchanged);
        }
        Ok(ReviewBatchDispatch::Created { batch, .. }) => {
            db.record_merge_intent_delta_review_batch(&intent.id, head, &batch.id)?;
            tracing::info!(
                work_item_id = %intent.work_item_id,
                pr_url = %intent.pr_url,
                intent_id = %intent.id,
                head_sha = %head,
                batch_id = %batch.id,
                "merge intent: dispatched AI delta review on automatic fix",
            );
        }
        Ok(ReviewBatchDispatch::AdmissionDeferred | ReviewBatchDispatch::LegacyExecution(_)) => {
            return Ok(Assessment::Unchanged);
        }
        Ok(ReviewBatchDispatch::AlreadyReviewed) => {
            let attempts = db.record_merge_intent_delta_dispatch_error(
                &intent.id,
                head,
                "Delta review unexpectedly reported AlreadyReviewed",
            )?;
            if attempts >= MAX_DELTA_REVIEW_DISPATCH_ATTEMPTS {
                if let Some(exc) = db.awaiting_broken_main_test_exception(&intent.id, head)? {
                    let reason = format!(
                        "Condition 3 not met: delta review could not start after {attempts} attempts (head reported already reviewed without a delta batch) to verify the out-of-scope broken-main test fix for {} (files: {}). Review these changes before requesting the merge again.",
                        boss_work_db::broken_main_test_exception::format_names(&exc.tests),
                        boss_work_db::broken_main_test_exception::format_names(&exc.out_of_scope_files),
                    );
                    let _ = db.reject_broken_main_test_exception_and_end(&intent.id, head, &reason)?;
                } else {
                    db.report_merge_intent_delta_review_failure(
                        &intent.id,
                        "Automatic repair review could not start: head reported already reviewed without a delta batch.",
                    )?;
                }
            }
            return Ok(Assessment::Progress);
        }
        Err(err) => {
            let attempts = db.record_merge_intent_delta_dispatch_error(&intent.id, head, &err.to_string())?;
            if attempts >= MAX_DELTA_REVIEW_DISPATCH_ATTEMPTS {
                if let Some(exc) = db.awaiting_broken_main_test_exception(&intent.id, head)? {
                    let reason = format!(
                        "Condition 3 not met: delta review could not start after {attempts} attempts ({err}) to verify the out-of-scope broken-main test fix for {} (files: {}). Review these changes before requesting the merge again.",
                        boss_work_db::broken_main_test_exception::format_names(&exc.tests),
                        boss_work_db::broken_main_test_exception::format_names(&exc.out_of_scope_files),
                    );
                    let _ = db.reject_broken_main_test_exception_and_end(&intent.id, head, &reason)?;
                } else {
                    db.report_merge_intent_delta_review_failure(
                        &intent.id,
                        &format!("Automatic repair review could not start after {attempts} attempts: {err}"),
                    )?;
                }
            }
            tracing::warn!(
                work_item_id = %intent.work_item_id,
                intent_id = %intent.id,
                head_sha = %head,
                ?err,
                "merge intent: AI delta review dispatch failed",
            );
        }
    }
    Ok(Assessment::Progress)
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

async fn approve_if_already_remediation_reviewed_or_dispatch_delta(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    dispatcher: &dyn DeltaReviewDispatcher,
    remediation_diff_review: bool,
) -> anyhow::Result<Assessment> {
    if remediation_diff_review && db.merge_intent_has_clean_post_request_review_batch(intent, head)? {
        let recorded = db.record_merge_intent_remediation_batch_approved(&intent.id, head)?;
        return Ok(if recorded {
            Assessment::Approved
        } else {
            Assessment::Unchanged
        });
    }
    dispatch_delta_review_for_head(db, intent, head, dispatcher).await
}

async fn assess_comparison(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    review: &dyn RepairReview,
    delta_review: Option<&dyn DeltaReviewDispatcher>,
    kind: ReviewKind,
    options: RemediationSettleOptions,
) -> anyhow::Result<Assessment> {
    if intent.decided_head_sha.as_deref() == Some(head)
        && intent.reason.as_deref() != Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
        && intent.reason.as_deref() != Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
        && (kind == ReviewKind::Repair || intent.reason.as_deref() != Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX))
    {
        return Ok(Assessment::Approved);
    }
    if db.is_merge_intent_awaiting_owner_decision(&intent.id, Some(head))? {
        return Ok(Assessment::Unchanged);
    }
    let workspace_snapshots = review.workspace_snapshots_enabled();
    let approved = intent.approved_head_sha.as_deref().expect("approved head checked");
    // The review fix is judged from its own baseline, which is also what a
    // background run is recorded under.
    let review_fix_baseline = match kind {
        ReviewKind::Repair => None,
        ReviewKind::ReviewFix => db.merge_intent_review_fix_baseline(intent)?,
    };
    let compare_base = review_fix_baseline.as_deref().unwrap_or(approved);
    let assessment_kind = match kind {
        ReviewKind::Repair => AssessmentKind::Ready,
        ReviewKind::ReviewFix => AssessmentKind::ReviewFix,
    };
    let run_state = review.review_state(&intent.pr_url, compare_base, head, assessment_kind);
    if run_state == ReviewRunState::Pending {
        return Ok(Assessment::Unchanged);
    }
    let recover_snapshot =
        kind == ReviewKind::Repair && (review.main_snapshot_recovery_enabled() || workspace_snapshots);
    // A finished result belongs to the attempt that started it, so it is read
    // without claiming another, even once the allowance is used up.
    let finished = match run_state {
        ReviewRunState::Ready => db.merge_repair_review_attempt(&intent.id, head, recover_snapshot)?,
        ReviewRunState::Idle | ReviewRunState::Pending => None,
    };
    let claimed = match finished {
        Some(attempt) => Some(attempt),
        None => db.claim_merge_repair_review_with_snapshot_recovery(&intent.id, head, recover_snapshot)?,
    };
    let Some((mut attempt, snapshot_retry)) = claimed else {
        if workspace_snapshots && intent.reason.as_deref() == Some("waiting_for_main_snapshot") {
            observe_wait(db, &intent.work_item_id, "waiting_for_main_snapshot");
        }
        return Ok(Assessment::Unchanged);
    };
    if finished.is_none() && attempt > 3 && !snapshot_retry {
        return stop_without_decision(
            db,
            intent,
            head,
            kind,
            delta_review,
            format!("{} did not finish after three attempts.", kind.label()),
        )
        .await;
    }
    let (result, revision_count) = match kind {
        ReviewKind::Repair => {
            let owner_decisions = db.recorded_owner_decisions_for_work_item(&intent.work_item_id)?;
            let ctx = RepairReviewContext { owner_decisions };
            let result = review.assess_for_ready(&intent.pr_url, approved, head, &ctx).await;
            (result, None)
        }
        ReviewKind::ReviewFix => {
            let revision_count = db.merge_intent_revision_generation(&intent.work_item_id)?;
            let stored_ctx = db.merge_intent_review_fix_context(intent)?;
            let context = ReviewFixContext {
                finding_files: stored_ctx.finding_files,
                finding_summaries: stored_ctx.finding_summaries,
            };
            let result = review
                .assess_review_fix(&intent.pr_url, compare_base, head, &context)
                .await;
            if !matches!(result, Ok(Decision::ReviewPending))
                && (db.merge_intent_revision_generation(&intent.work_item_id)? != revision_count
                    || db.merge_intent_repair_pending(intent)?)
            {
                return Ok(Assessment::Progress);
            }
            (result, Some(revision_count))
        }
    };
    // Nothing has been decided yet, so nothing below may change: in particular
    // an outstanding main-snapshot requirement stays.
    if matches!(result, Ok(Decision::ReviewPending)) {
        // The recorded result answered a different request and a new execution
        // replaced it; count that one.
        if finished.is_some() {
            db.count_merge_repair_review_attempt(&intent.id, head)?;
        }
        return Ok(Assessment::Unchanged);
    }
    let result = match result {
        Ok(Decision::ComparisonUnavailable {
            detail,
            retryable: false,
        }) if snapshot_retry && workspace_snapshots => Ok(Decision::CannotVerifyRebase(detail)),
        Ok(Decision::ComparisonUnavailable { detail, .. }) if snapshot_retry => {
            Ok(Decision::AwaitingMainSnapshot(detail))
        }
        Ok(Decision::ComparisonUnavailable {
            detail,
            retryable: true,
        }) => Err(TransientFailure(detail)),
        Ok(Decision::ComparisonUnavailable { detail, .. }) => Ok(Decision::NeedsReview(detail)),
        other => other,
    };
    // The main check stays outstanding, across any number of failed retries,
    // until main has been examined. A later failure, such as the model not
    // answering, is an ordinary one with its own three attempts. Also clear
    // any stale `waiting_for_main_snapshot` reason left by an earlier head.
    if !matches!(&result, Ok(Decision::AwaitingMainSnapshot(_)))
        && (snapshot_retry || intent.reason.as_deref() == Some("waiting_for_main_snapshot"))
    {
        db.clear_main_snapshot_requirement(&intent.id, head)?;
        if snapshot_retry {
            attempt = 1;
        }
    }
    match result {
        Ok(Decision::ReviewPending) => unreachable!("returned above"),
        Ok(Decision::CannotVerifyRebase(detail)) => {
            db.hold_merge_intent_for_owner_judgement(
                &intent.id,
                head,
                "Can't verify rebase equivalence. The merge request is held for your decision.",
                "Boss could not verify that the rebase preserves the approved change. Inspect the approved and current PR changes, then confirm or decline the merge decision.",
                &detail,
            )?;
            observe_wait(db, &intent.work_item_id, "cannot_verify_rebase_equivalence");
            Ok(Assessment::Progress)
        }
        Ok(Decision::AwaitingMainSnapshot(detail)) => {
            db.record_merge_repair_review_failure(&intent.id, head, "main_snapshot", &detail)?;
            if workspace_snapshots {
                db.record_merge_main_snapshot_wait(&intent.id, head)?;
                observe_wait(db, &intent.work_item_id, "waiting_for_main_snapshot");
            }
            tracing::warn!(intent_id = %intent.id, head_sha = %head, attempt, %detail,
                "merge intent: main snapshot unavailable; keeping request for retry");
            Ok(Assessment::Progress)
        }
        Ok(Decision::Equivalent(summary)) => {
            let recorded = match revision_count {
                Some(generation) => {
                    db.record_merge_intent_review_fix_continued(&intent.id, head, &summary, generation)?
                }
                None => db.record_merge_intent_review(&intent.id, head, &summary)?,
            };
            Ok(if recorded {
                Assessment::Approved
            } else {
                Assessment::Unchanged
            })
        }
        Ok(Decision::NeedsOwnerJudgement(escalation)) => {
            match kind {
                ReviewKind::Repair => {
                    let mut note = escalation.ending.map(|note| *note).unwrap_or_else(|| {
                        boss_work_db::merge_request_ended::legacy_explanation(
                            approved,
                            head,
                            &format!("{}\n{}", escalation.reason, escalation.detail),
                        )
                    });
                    if options.broken_main_test_exception
                        && escalation.broken_main_exception_eligible
                        && note.reason == boss_protocol::MergeRequestEndReason::OutsideScope
                        && !note.files.is_empty()
                        && let Some(assessment) = match options.broken_main_probe {
                            Some(probe) => {
                                broken_main::try_start_broken_main_exception_with_probe(
                                    db,
                                    intent,
                                    head,
                                    delta_review,
                                    &mut note,
                                    probe,
                                )
                                .await?
                            }
                            None => {
                                broken_main::try_start_broken_main_exception(db, intent, head, delta_review, &mut note)
                                    .await?
                            }
                        }
                    {
                        return Ok(assessment);
                    }
                    db.end_merge_request_after_repair(&intent.id, &note)?;
                    return Ok(Assessment::Progress);
                }
                ReviewKind::ReviewFix => {
                    let fallback = escalation
                        .review
                        .unwrap_or_else(|| boss_protocol::MergeRepairReview::fallback(escalation.detail));
                    db.hold_merge_intent_after_structured_review_fix(&intent.id, head, &fallback)?;
                }
            }
            Ok(Assessment::Progress)
        }
        Ok(Decision::StructuredNeedsReview(review)) => {
            match kind {
                ReviewKind::Repair => {
                    if let Some(dispatcher) = delta_review {
                        return approve_if_already_remediation_reviewed_or_dispatch_delta(
                            db,
                            intent,
                            head,
                            dispatcher,
                            options.remediation_diff_review,
                        )
                        .await;
                    }
                    db.hold_merge_intent_after_structured_review(&intent.id, head, &review)?;
                }
                ReviewKind::ReviewFix => db.hold_merge_intent_after_structured_review_fix(&intent.id, head, &review)?,
            }
            Ok(Assessment::Progress)
        }
        Ok(Decision::NeedsReview(detail) | Decision::ComparisonUnavailable { detail, .. }) => {
            match kind {
                ReviewKind::Repair => {
                    if let Some(dispatcher) = delta_review {
                        return approve_if_already_remediation_reviewed_or_dispatch_delta(
                            db,
                            intent,
                            head,
                            dispatcher,
                            options.remediation_diff_review,
                        )
                        .await;
                    }
                    db.hold_merge_intent_after_review(&intent.id, head, &detail)?;
                }
                ReviewKind::ReviewFix => {
                    let mut fallback = boss_protocol::MergeRepairReview::fallback(detail);
                    if let Some(concern) = &fallback.primary_concern {
                        fallback.summary = concern.clone();
                    }
                    db.hold_merge_intent_after_structured_review_fix(&intent.id, head, &fallback)?;
                }
            }
            Ok(Assessment::Progress)
        }
        Err(err) => {
            db.record_merge_repair_review_failure(&intent.id, head, "transient", &err.to_string())?;
            if attempt < 3 {
                return Ok(Assessment::Progress);
            }
            stop_without_decision(
                db,
                intent,
                head,
                kind,
                delta_review,
                format!("{} failed three times: {err}", kind.label()),
            )
            .await
        }
    }
}

async fn stop_without_decision(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    kind: ReviewKind,
    delta_review: Option<&dyn DeltaReviewDispatcher>,
    detail: String,
) -> anyhow::Result<Assessment> {
    if kind == ReviewKind::Repair
        && let Some(dispatcher) = delta_review
    {
        return dispatch_delta_review_for_head(db, intent, head, dispatcher).await;
    }
    let cause = match kind {
        ReviewKind::Repair => MergeDecisionCause::RepairReviewUnavailable,
        ReviewKind::ReviewFix => MergeDecisionCause::ReviewFixReviewUnavailable,
    };
    db.hold_merge_intent_for_owner_decision(&intent.id, Some(head), cause, &detail, true)?;
    Ok(Assessment::Progress)
}
