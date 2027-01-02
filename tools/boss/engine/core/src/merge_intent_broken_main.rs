//! Thin `engine/core` wiring for the narrow broken-main test-fix exception.
//!
//! Target-level evidence evaluation, commit-lineage checks, timestamp
//! validation, and live CI probing live in
//! `boss_engine_merge_intent_review::broken_main`.

use boss_engine_merge_intent_review::broken_main::{
    BrokenMainEligibility, BrokenMainEvaluationInput, BrokenMainEvidenceKind, BrokenMainEvidenceRecord,
    CandidateMainWait, CandidateRemediation, EVIDENCE_WINDOW_SECS, LiveMainTestEvidenceProbe, MainTestEvidenceProbe,
    evaluate_broken_main_evidence,
};
use boss_protocol::{MergeIntent, MergeRequestEndReason, MergeRequestEnded};
use boss_work_db::{
    BrokenMainEvidence, BrokenMainEvidenceSource, CandidateCiRemediation, CandidateMainRedWait,
    RecordBrokenMainException, WorkDb,
};

use super::{DeltaReviewDispatcher, continuation};

fn format_list(items: &[String]) -> String {
    items.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ")
}

fn ending_with_reason(mut note: MergeRequestEnded, condition_detail: String) -> MergeRequestEnded {
    note.reason = MergeRequestEndReason::OutsideScope;
    let existing = note.detail.trim();
    note.detail = if existing.is_empty() {
        condition_detail
    } else {
        format!("{existing}\n\nBroken-main test-fix exception did not apply — {condition_detail}")
    };
    note
}

fn map_remediation(rem: CandidateCiRemediation) -> CandidateRemediation {
    CandidateRemediation::builder()
        .pr_url(rem.pr_url)
        .pr_number(rem.pr_number)
        .head_sha_at_trigger(rem.head_sha_at_trigger)
        .failed_checks(rem.failed_checks)
        .maybe_failure_detail(rem.failure_detail)
        .maybe_log_excerpt(rem.log_excerpt)
        .created_at(rem.created_at)
        .build()
}

fn map_main_wait(wait: CandidateMainRedWait) -> CandidateMainWait {
    CandidateMainWait::builder()
        .check_name(wait.check_name)
        .failing_main_sha(wait.failing_main_sha)
        .maybe_failing_main_build_url(wait.failing_main_build_url)
        .build()
}

fn map_evidence(ev: BrokenMainEvidenceRecord) -> BrokenMainEvidence {
    let source = match ev.source {
        BrokenMainEvidenceKind::MainBuild => BrokenMainEvidenceSource::MainBuild,
        BrokenMainEvidenceKind::OtherPr => BrokenMainEvidenceSource::OtherPr,
    };
    BrokenMainEvidence::builder()
        .target(ev.target)
        .source(source)
        .maybe_check_name(ev.check_name)
        .maybe_url(ev.url)
        .maybe_commit_sha(ev.commit_sha)
        .summary(ev.summary)
        .build()
}

/// Evaluate Conditions 1 and 2 for an `OutsideScope` repair escalation using
/// the production [`LiveMainTestEvidenceProbe`].
pub(super) async fn try_start_broken_main_exception(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    delta_review: Option<&dyn DeltaReviewDispatcher>,
    note: &mut MergeRequestEnded,
) -> anyhow::Result<Option<continuation::Assessment>> {
    try_start_broken_main_exception_with_probe(db, intent, head, delta_review, note, &LiveMainTestEvidenceProbe).await
}

/// Evaluate Conditions 1 and 2 for an `OutsideScope` repair escalation with an
/// injectable [`MainTestEvidenceProbe`].
pub(super) async fn try_start_broken_main_exception_with_probe(
    db: &WorkDb,
    intent: &MergeIntent,
    head: &str,
    delta_review: Option<&dyn DeltaReviewDispatcher>,
    note: &mut MergeRequestEnded,
    probe: &dyn MainTestEvidenceProbe,
) -> anyhow::Result<Option<continuation::Assessment>> {
    if note.reason != MergeRequestEndReason::OutsideScope || note.files.is_empty() {
        return Ok(None);
    }
    let Some(dispatcher) = delta_review else {
        *note = ending_with_reason(
            note.clone(),
            format!(
                "Condition 3 not met: delta AI review is unavailable to verify the out-of-scope files ({}). Review these changes before requesting the merge again.",
                format_list(&note.files)
            ),
        );
        return Ok(None);
    };

    let self_rems: Vec<CandidateRemediation> = db
        .repair_ci_remediations_for_head(intent, head)?
        .into_iter()
        .map(map_remediation)
        .collect();
    let now_epoch = boss_engine_utils::epoch_time::now_epoch_secs();
    let reference_epoch = self_rems
        .iter()
        .map(|r| r.created_at)
        .max()
        .filter(|&ts| ts > 0)
        .unwrap_or(now_epoch);
    let other_rems: Vec<CandidateRemediation> = if self_rems.is_empty() {
        Vec::new()
    } else {
        db.recent_other_pr_ci_remediations(intent, head, EVIDENCE_WINDOW_SECS, reference_epoch)?
            .into_iter()
            .map(map_remediation)
            .collect()
    };
    let main_waits: Vec<CandidateMainWait> = if self_rems.is_empty() {
        Vec::new()
    } else if let Some(repo_slug) = boss_github::pr_url::repo_from_pr_url(&intent.pr_url) {
        db.recent_main_red_waits_for_repo(repo_slug)?
            .into_iter()
            .map(map_main_wait)
            .collect()
    } else {
        Vec::new()
    };

    let input = BrokenMainEvaluationInput {
        pr_url: &intent.pr_url,
        approved_head: &note.approved_head,
        repaired_head: head,
        out_of_scope_files: &note.files,
        self_remediations: &self_rems,
        other_remediations: &other_rems,
        main_waits: &main_waits,
        now_epoch,
    };
    let (matched_tests, evidence) = match evaluate_broken_main_evidence(&input, probe).await {
        BrokenMainEligibility::Qualified {
            matched_tests,
            evidence,
        } => (
            matched_tests,
            evidence.into_iter().map(map_evidence).collect::<Vec<_>>(),
        ),
        BrokenMainEligibility::NotMet { detail } => {
            *note = ending_with_reason(note.clone(), detail);
            return Ok(None);
        }
    };

    let record = RecordBrokenMainException::builder()
        .intent_id(&intent.id)
        .approved_head_sha(&note.approved_head)
        .head_sha(head)
        .out_of_scope_files(note.files.clone())
        .tests(matched_tests)
        .evidence(evidence)
        .maybe_comparison(note.comparison.clone())
        .build();
    if !db.record_broken_main_test_exception_awaiting_review(&record)? {
        *note = ending_with_reason(
            note.clone(),
            format!(
                "Condition 3 not met: could not hold the merge request for delta AI review of the out-of-scope files ({}). Review these changes before requesting the merge again.",
                format_list(&note.files)
            ),
        );
        return Ok(None);
    }
    let Some(refreshed) = db.active_merge_intent(&intent.work_item_id, &intent.pr_url)? else {
        return Ok(Some(continuation::Assessment::Progress));
    };
    let assessment = continuation::dispatch_delta_review_for_head(db, &refreshed, head, dispatcher).await?;
    Ok(Some(if assessment == continuation::Assessment::Unchanged {
        continuation::Assessment::Progress
    } else {
        assessment
    }))
}
