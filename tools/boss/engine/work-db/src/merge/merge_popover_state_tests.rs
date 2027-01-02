//! Deterministic resolver inputs for every typed merge presentation.
use super::invariant_tests::{assert_someone_acts_next, card, ended_intent};
use super::*;
use boss_protocol::{MERGE_INTENT_ACTIVE, MERGE_INTENT_LAPSED, MergeBlockingState};

fn block(kind: &str) -> Box<MergeBlockingState> {
    Box::new(
        MergeBlockingState::builder()
            .kind(kind)
            .badge_label("Blocked")
            .status_line("The merge cannot continue.")
            .tooltip("The merge needs attention.")
            .build(),
    )
}

fn fixture(state: Presentation) -> (Task, Option<boss_protocol::MergeRequestEnded>) {
    use Presentation::*;
    let mut task = card();
    let mut note = None;
    let active = || ended_intent(MERGE_INTENT_ACTIVE, None, None, None);
    let stopped = |reason, detail| ended_intent(MERGE_INTENT_NEEDS_REVIEW, reason, detail, None);
    match state {
        ReviewFindingsNeedAttention => task.ai_review_state = Some("reviewed_with_findings".into()),
        AutomaticRepairReviewNeedsAttention => {
            task.merge_intent = Some(ended_intent(MERGE_INTENT_ACTIVE,
                Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW), Some("Review transport failed."), None));
        }
        PlanReviewPending => {
            task.design_plan_signoff = Some(Box::new(serde_json::from_value(serde_json::json!({
                "state": "pending_merge", "proposal_id": "plan", "reviewed_pr_url": task.pr_url,
                "reviewed_pr_head_sha": "head", "in_scope_entry_count": 1,
                "estimated_changed_files": 1, "estimated_changed_lines": 5,
                "size_summary": "One change", "approval_statement": "Review the plan.", "blocks_merge": true
            })).unwrap()));
        }
        ConflictCleared => {
            task.status = TaskStatus::Blocked;
            task.blocked_reason = Some("merge_conflict".into());
            task.pr_mergeable_state = Some("mergeable".into());
        }
        ReviewNeeded => task.merge_intent = Some(stopped(Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION), None)),
        AwaitingBackgroundReview => {
            task.status = TaskStatus::Blocked;
            task.blocked_reason = Some(boss_protocol::BLOCKED_REASON_AWAITING_GATEKEEPER.into());
        }
        ParentPullRequest => {
            task.revision_parent_pr_url = task.pr_url.take();
        }
        NoPullRequest => task.pr_url = None,
        CouldNotPauseMerging => task.merge_queue_detail = Some(r#"{"disarm_error":"failed"}"#.into()),
        Merged => task.merge_queue_state = Some("merged".into()),
        MergedBeforePause => task.merge_queue_detail = Some(serde_json::json!({
            "source": "conflict_resolution", "status_label": "Merged on GitHub before auto-merge could be turned off"
        }).to_string()),
        CouldNotResumeMerging => task.merge_queue_detail = Some(r#"{"rearm_error":"failed"}"#.into()),
        ConflictFixStopped => {
            task.has_in_progress_revision = true;
            let mut blocking = block("conflict");
            blocking.popover_title = Some(crate::merge_blocking::HALTED_CONFLICT_FIX_TITLE.into());
            task.merge_blocking_state = Some(blocking);
        }
        ResolvingConflicts => task.merge_queue_state = Some("resolving_conflicts".into()),
        Paused => task.merge_queue_detail = Some(r#"{"source":"conflict_resolution","paused_label":"Repair stopped"}"#.into()),
        WaitingToResolveConflicts => {
            task.pr_mergeable_state = Some("conflicting".into());
            task.conflict_resolution_deferred = true;
        }
        ConflictFixFailed => {
            task.pr_mergeable_state = Some("conflicting".into());
            let mut blocking = block("conflict");
            blocking.conflict_fix_failed = true;
            task.merge_blocking_state = Some(blocking);
        }
        ConflictNeedsAttention => task.pr_mergeable_state = Some("conflicting".into()),
        WaitingOnAnotherChange => {
            task.has_in_progress_revision = true;
            task.in_revision_blocked_only = true;
            task.in_progress_revision_status = Some(Box::new(boss_protocol::StatusReasonSummary::builder()
                .tone("pending").summary("Waiting on a dependency").next_actor(NEXT_ACTOR_EXTERNAL)
                .next_step(crate::wait_root::NOTHING_NEEDED_STEP)
                .blockers(vec![boss_protocol::WaitBlockerRef::builder()
                    .work_item_id("dependency").product_id("product").kind("task").title("Dependency")
                    .status("active").build()]).build()));
        }
        WaitingForRevision => {
            task.has_in_progress_revision = true;
            task.in_revision_blocked_only = true;
            task.in_progress_revision_status = Some(Box::new(boss_protocol::StatusReasonSummary::builder()
                .tone("pending").summary("Waiting for main checks").next_actor(NEXT_ACTOR_EXTERNAL).build()));
        }
        ChangesNeedAttention => {
            task.has_in_progress_revision = true;
            task.in_revision_blocked_only = true;
        }
        HeldForReviewFix => {
            task.has_in_progress_revision = true;
            task.merge_intent = Some(ended_intent(MERGE_INTENT_ACTIVE,
                Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX), None, None));
        }
        UpdatingThePullRequest => task.has_in_progress_revision = true,
        RepairingChecks => {
            task.ci_required_state = Some("fail".into());
            task.merge_queue_detail = Some(r#"{"source":"ci_repair"}"#.into());
        }
        RetryingChecks => {
            task.ci_required_state = Some("fail".into());
            task.ci_failure_classifications.push(boss_protocol::CiFailureClassification::builder()
                .id("retry").work_item_id("card").pr_url(task.pr_url.clone().unwrap()).head_sha("head")
                .check_name("Build").job_id("job").verdict("infra").decision("pending_retry").created_at("1").build());
        }
        ChecksFailed => task.ci_required_state = Some("fail".into()),
        ChangesRequested => task.review_required_state = Some("changes_requested".into()),
        AiReviewNeedsAttention => task.review_blocked_category = Some("review_gave_up".into()),
        AiReviewHasNotStarted => {
            task.merge_intent = Some(active());
            task.ai_review_state = Some("not_reviewed".into());
        }
        WaitingForAiReview => {
            task.merge_intent = Some(active());
            task.ai_review_state = Some("review_queued".into());
        }
        ReviewingAutomaticFix => task.merge_intent = Some(ended_intent(MERGE_INTENT_ACTIVE,
            Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW), None, None)),
        WaitingForBoss => {
            let mut blocking = block("merge_blocked");
            blocking.next_actor = Some(NEXT_ACTOR_BOSS.into());
            task.merge_blocking_state = Some(blocking);
        }
        NeedsAttention => task.merge_blocking_state = Some(block("merge_blocked")),
        QueueRejected => task.merge_blocking_state = Some(block("queue_rejected")),
        RequeuedAfterFailure => {
            task.merge_queue_state = Some("queued".into());
            task.merge_queue_detail = Some(r#"{"queue_requeue":true,"status_label":"Retrying the queue"}"#.into());
        }
        InQueue => task.merge_queue_state = Some("queued".into()),
        ApprovalRequired => task.review_required_state = Some("required".into()),
        GithubRateLimit | GithubUnavailable => {
            let mut intent = active();
            intent.retry_at = Some(100);
            intent.detail = Some(if state == GithubRateLimit { "GitHub rate limit; retry scheduled." }
                else { "GitHub unavailable; retry scheduled." }.into());
            task.merge_intent = Some(intent);
        }
        Continued => task.merge_intent = Some(ended_intent(MERGE_INTENT_ACTIVE, None,
            Some(&format!("{MERGE_INTENT_CONTINUED_REVIEW_FIX_PREFIX}Minor fix.")), None)),
        WaitingForChecks => {
            task.merge_intent = Some(active());
            task.ci_required_state = Some("in_progress".into());
        }
        Requested => task.merge_intent = Some(active()),
        NoConflicts => task.pr_mergeable_state = Some("mergeable".into()),
        NotRequested => {}
        RequestEnded => task.merge_intent = Some(ended_intent(MERGE_INTENT_LAPSED,
            Some(MERGE_INTENT_REASON_ATTEMPT_ENDED), None, None)),
        RetryLimitReached => task.merge_intent = Some(stopped(Some(MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED), None)),
        RemovedFromQueue => task.merge_intent = Some(stopped(Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE), None)),
        RequestAgain => task.merge_intent = Some(stopped(Some(MERGE_INTENT_REASON_BLOCKED), None)),
        CannotVerifyRebaseEquivalence => task.merge_intent = Some(stopped(None,
            Some("Review before merging: Can't verify rebase equivalence."))),
        RecordedRequestEnded => {
            task.merge_intent = Some(stopped(None, None));
            note = Some(boss_protocol::MergeRequestEnded::builder()
                .reason(boss_protocol::MergeRequestEndReason::OutsideScope).files(vec!["src/view.rs".into()])
                .approved_head("before").repaired_head("after").detail("The repair changed behavior.").build());
        }
        ReviewFixNeedsAttention => {
            task.merge_intent = Some(ended_intent(MERGE_INTENT_ACTIVE,
                Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX), None, None));
            let mut blocking = block("merge_blocked");
            blocking.popover_title = Some("Merge: needs attention".into());
            blocking.next_actor = Some(NEXT_ACTOR_HUMAN.into());
            task.merge_blocking_state = Some(blocking);
        }
        CheckingRebase => {
            task.merge_intent = Some(ended_intent(MERGE_INTENT_ACTIVE,
                Some("waiting_for_main_snapshot"), None, None));
            let mut blocking = block("merge_blocked");
            blocking.popover_title = Some("Merge: checking rebase".into());
            blocking.next_actor = Some(NEXT_ACTOR_BOSS.into());
            task.merge_blocking_state = Some(blocking);
        }
    }
    (task, note)
}

#[test]
fn every_presentation_has_a_deterministic_resolver_row() {
    for &state in Presentation::ALL {
        let (task, note) = fixture(state);
        let status = resolve_with_admission_and_note(&task, None, None, false, note.as_ref());
        assert_eq!(status.stage, state.stage(), "{state:?}: {status:?}");
        if let Some(note) = note {
            assert_eq!(status.ended_request.as_ref(), Some(&note));
        } else {
            assert_eq!(status.summary, state.summary(), "{state:?}");
        }
        assert_someone_acts_next(&task, None, &status);
    }
}
