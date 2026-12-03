use super::*;
use crate::work::{
    AI_REVIEW_STATE_NOT_REVIEWED, AI_REVIEW_STATE_REVIEW_QUEUED, AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS,
    AI_REVIEW_STATE_REVIEWING, CiRemediationInsertInput, ConflictResolutionInsertInput, CreateExecutionInput,
    ExecutionStatus, GithubMergeIntentInsertInput, PrPollStateInput, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
    REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS, REVIEW_GATE_OUTCOME_SKIPPED_NOOP, ReviewVerdictInput, WorkItemPatch,
};
use boss_execution_contracts::NoopExecutionPublisher;
use boss_protocol::{
    ExecutionKind, MERGE_BLOCKING_KIND_CONFLICT, MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_INTENT_ACTIVE,
    MERGE_INTENT_LAPSED, MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE,
};

const PR: &str = "https://github.com/example/repo/pull/42";
const APPROVED: &str = "aaaaaaa1111111111111111111111111111111aa";
const FIXED: &str = "bbbbbbb2222222222222222222222222222222bb";

fn intent(approved: Option<&str>) -> MergeIntent {
    MergeIntent::builder()
        .id("mi_1")
        .work_item_id("task_1")
        .pr_url(PR)
        .status(MERGE_INTENT_ACTIVE)
        .maybe_approved_head_sha(approved)
        .requested_at("100")
        .build()
}

fn fixes(ci_fixes: usize, conflict_resolutions: usize) -> MergeIntentRemediation {
    MergeIntentRemediation {
        fix_owed: false,
        fix_owed_age_secs: None,
        ci_fixes,
        conflict_resolutions,
    }
}

fn returned(outcome: Outcome) -> MergeIntentEnd {
    match outcome {
        Outcome::Return(end) => end,
        Outcome::Wait | Outcome::Resume(_) => panic!("expected the request to end"),
    }
}

#[test]
fn an_owed_fix_is_waited_for_whatever_the_heads_say() {
    let owed = MergeIntentRemediation {
        fix_owed: true,
        ..Default::default()
    };
    assert_eq!(decide(&intent(Some(APPROVED)), Some(APPROVED), owed), Outcome::Wait);
    assert_eq!(decide(&intent(Some(APPROVED)), Some(FIXED), owed), Outcome::Wait);
    let still_fresh = MergeIntentRemediation {
        fix_owed: true,
        fix_owed_age_secs: Some(FIX_OWED_GIVE_UP_AFTER_SECS - 1),
        ..Default::default()
    };
    assert_eq!(
        decide(&intent(Some(APPROVED)), Some(APPROVED), still_fresh),
        Outcome::Wait
    );
}

#[test]
fn an_owed_fix_that_is_never_started_returns_to_review() {
    let stale = MergeIntentRemediation {
        fix_owed: true,
        fix_owed_age_secs: Some(FIX_OWED_GIVE_UP_AFTER_SECS),
        ..Default::default()
    };
    let end = returned(decide(&intent(Some(APPROVED)), Some(APPROVED), stale));
    assert_eq!(end.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(end.reason, MERGE_INTENT_REASON_NO_DECISION);
    assert!(end.detail.unwrap().contains("no CI fix was started"));
    let earlier_attempt = MergeIntentRemediation {
        fix_owed: true,
        fix_owed_age_secs: Some(FIX_OWED_GIVE_UP_AFTER_SECS),
        ci_fixes: 1,
        conflict_resolutions: 0,
    };
    let end = returned(decide(&intent(Some(APPROVED)), Some(APPROVED), earlier_attempt));
    assert_eq!(
        end.status, MERGE_INTENT_NEEDS_REVIEW,
        "an earlier attempt does not satisfy the obligation"
    );
}

#[test]
fn automatic_repairs_continue_the_original_request() {
    for remediation in [fixes(1, 0), fixes(0, 2), fixes(1, 1)] {
        assert_eq!(
            decide(&intent(Some(APPROVED)), Some(FIXED), remediation),
            Outcome::Resume(FIXED.into())
        );
    }
}

#[test]
fn a_pr_changed_with_no_fix_to_account_for_it_needs_review() {
    let end = returned(decide(&intent(Some(APPROVED)), Some(FIXED), fixes(0, 0)));
    assert_eq!(end.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(end.reason, MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION);
}

#[test]
fn a_missing_submission_waits_for_a_repair_event() {
    assert_eq!(
        decide(&intent(Some(APPROVED)), Some(APPROVED), fixes(0, 0)),
        Outcome::Wait
    );
}

#[test]
fn a_head_that_cannot_be_compared_is_never_treated_as_unchanged() {
    for (approved, current) in [(None, Some(FIXED)), (Some(APPROVED), None), (None, None)] {
        let end = returned(decide(&intent(approved), current, fixes(1, 0)));
        assert_eq!(end.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(end.reason, MERGE_INTENT_REASON_NO_DECISION);
    }
}

struct TestExecutor;

struct EquivalentRepair;
#[async_trait::async_trait]
impl boss_engine_merge_intent_review::RepairReview for EquivalentRepair {
    async fn assess(&self, _: &str, _: &str, _: &str) -> anyhow::Result<boss_engine_merge_intent_review::Decision> {
        Ok(boss_engine_merge_intent_review::Decision::Equivalent(
            "src/lib.rs: mechanical reconciliation".into(),
        ))
    }
}

#[tokio::test]
async fn a_mechanical_repair_waiting_for_checks_keeps_the_original_approval() {
    struct WaitingExecutor;
    #[async_trait::async_trait]
    impl DirectMergeExecutor for WaitingExecutor {
        async fn execute(&self, _: &str) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
            Err(crate::merge_when_ready::WaitingForChecks { head_sha: FIXED.into() }.into())
        }
        async fn disarm(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    let request = f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    f.db.start_merge_conflict_resolution(id, PR, "main").unwrap();
    let attempt =
        f.db.insert_conflict_resolution(
            ConflictResolutionInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .head_sha_before(APPROVED)
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_conflict_resolution_succeeded(&attempt.id, Some(FIXED))
        .unwrap();
    f.probe(FIXED, "success");
    crate::merge_when_ready::resume_after_conflict(&f.db, &NoopExecutionPublisher, &f.candidate, &WaitingExecutor)
        .await;
    assert!(!f.db.merge_conflict_resolution_requested(id, PR).unwrap());
    let held = f.standing().unwrap();
    assert_eq!(held.id, request.id);
    assert_eq!(held.approved_head_sha, request.approved_head_sha);
    assert_eq!(held.requested_at, request.requested_at);
    f.probe(FIXED, "pending");
    f.settle().await;
    assert!(f.db.get_active_github_merge_intent(id, PR).unwrap().is_none());
    f.probe(FIXED, "success");
    f.settle().await;
    assert_eq!(f.standing().unwrap().id, request.id);
    assert_eq!(f.standing().unwrap().automatic_merges, 1);
}

#[tokio::test]
async fn revision_handoff_disarms_the_submission_but_keeps_the_merge_request() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    let request = f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    f.db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(id)
            .pr_url(PR)
            .head_sha(APPROVED)
            .build(),
        "{}",
    )
    .unwrap();
    f.db.start_merge_conflict_resolution(id, PR, "main").unwrap();
    let attempt =
        f.db.insert_conflict_resolution(
            ConflictResolutionInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .head_sha_before(APPROVED)
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.set_conflict_resolution_revision_task_id(&attempt.id, "revision")
        .unwrap();
    assert!(f.db.merge_disarm_pending(id, PR).unwrap());
    assert_eq!(f.standing().unwrap().id, request.id);
    f.db.mark_conflict_resolution_succeeded(&attempt.id, Some(FIXED))
        .unwrap();
    f.probe(FIXED, "success");
    f.settle().await;
    assert_eq!(f.standing().unwrap().automatic_merges, 0, "finish the old disarm first");
    crate::merge_when_ready::disarm_stopped_merge(&f.db, &NoopExecutionPublisher, &f.candidate, &TestExecutor).await;
    f.settle().await;
    let resumed = f.standing().unwrap();
    assert_eq!(resumed.id, request.id);
    assert_eq!(resumed.automatic_merges, 1);
    assert_eq!(
        f.db.get_active_github_merge_intent(id, PR).unwrap().unwrap().head_sha,
        FIXED
    );
}

#[tokio::test]
async fn exhausted_ci_and_manual_stop_end_the_request_with_the_reason() {
    for manual in [true, false] {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        if manual {
            f.db.stop_merge_conflict_resolution(id, "manual_abandon").unwrap();
        } else {
            f.db.mark_chore_blocked_ci_failure_exhausted(id, PR).unwrap();
        }
        f.settle().await;
        assert!(f.standing().is_none());
        let detail = f.on_card().unwrap().detail.unwrap();
        assert!(
            detail.contains(if manual {
                "stopped manually"
            } else {
                "required checks still fail"
            }),
            "{detail}"
        );
    }
}

#[async_trait::async_trait]
impl DirectMergeExecutor for TestExecutor {
    async fn execute(&self, _: &str) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
        panic!("continuation must pin its head");
    }
    async fn execute_matching_head(
        &self,
        _: &str,
        head: Option<&str>,
    ) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
        Ok(crate::merge_when_ready::DirectMergeSuccess {
            head_sha: head.unwrap().into(),
        })
    }
    async fn disarm(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn cancellation_or_requested_changes_prevent_automatic_resubmission() {
    for cancel in [true, false] {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        if cancel {
            f.db.update_work_item(
                id,
                WorkItemPatch {
                    status: Some("active".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        } else {
            f.db.update_task_pr_poll_state(
                id,
                PrPollStateInput {
                    caller: "merge_intent_test",
                    ci_required_state: "success",
                    review_required_state: "changes_requested",
                    pr_mergeable_state: "mergeable",
                    pr_head_sha: Some(APPROVED),
                    ..Default::default()
                },
            )
            .unwrap();
        }
        f.settle().await;
        assert!(f.standing().is_none());
        assert!(f.db.get_active_github_merge_intent(id, PR).unwrap().is_none());
        if !cancel {
            assert!(
                f.on_card()
                    .unwrap()
                    .detail
                    .unwrap()
                    .contains("reviewer requested changes")
            );
        }
    }
}

struct CancellingExecutor<'a>(&'a WorkDb);

#[async_trait::async_trait]
impl DirectMergeExecutor for CancellingExecutor<'_> {
    async fn execute(&self, _: &str) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
        panic!("must pin the head")
    }
    async fn execute_matching_head(
        &self,
        _: &str,
        head: Option<&str>,
    ) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
        let conn = self.0.connect()?;
        conn.execute(
            "UPDATE merge_intents SET status = 'withdrawn' WHERE status = 'active'",
            [],
        )?;
        Ok(crate::merge_when_ready::DirectMergeSuccess {
            head_sha: head.unwrap().into(),
        })
    }
    async fn disarm(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn cancellation_during_submission_leaves_a_disarm_instead_of_reviving_intent() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    let attempt =
        f.db.insert_conflict_resolution(
            ConflictResolutionInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .head_sha_before(APPROVED)
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_conflict_resolution_succeeded(&attempt.id, Some(APPROVED))
        .unwrap();
    settle_after_clean_probe(
        &f.db,
        &NoopExecutionPublisher,
        &f.candidate,
        &CancellingExecutor(&f.db),
        &EquivalentRepair,
    )
    .await;
    assert!(f.standing().is_none());
    assert!(f.db.get_active_github_merge_intent(id, PR).unwrap().is_none());
    assert!(f.db.merge_disarm_pending(id, PR).unwrap());
}

#[tokio::test]
async fn a_repair_receipt_does_not_authorize_an_unrelated_push() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    let intent = f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    let attempt =
        f.db.insert_conflict_resolution(
            ConflictResolutionInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .head_sha_before(APPROVED)
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_conflict_resolution_succeeded(&attempt.id, Some(FIXED))
        .unwrap();
    f.probe("unrelated-push", "success");
    f.settle().await;
    assert!(f.db.get_active_github_merge_intent(id, PR).unwrap().is_none());
    assert!(!f.db.merge_intent_repaired_head(&intent, "unrelated-push").unwrap());
    assert!(f.db.merge_intent_repaired_head(&intent, FIXED).unwrap());
}

struct Fixture {
    db: WorkDb,
    candidate: PendingMergeCheck,
}

/// A chore in review on [`PR`], probed green and mergeable at `head`.
fn fixture(head: &str) -> Fixture {
    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Merge intent");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Ship it");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let fixture = Fixture {
        db,
        candidate: PendingMergeCheck {
            work_item_id: task.id,
            product_id: product.id,
            pr_url: PR.into(),
        },
    };
    fixture.probe(head, "success");
    fixture
}

impl Fixture {
    fn probe(&self, head: &str, ci: &'static str) {
        self.observe(head, ci);
        // Ready requires a current-head AI state that is not still due.
        // A green probe with a review due lands in AI Review, and settle is
        // a no-op. A no-op skip records a skip verdict instead.
        if ci == "success" {
            self.mark_head_reviewed_clean(head);
        }
    }

    fn observe(&self, head: &str, ci: &'static str) {
        self.db
            .update_task_pr_poll_state(
                &self.candidate.work_item_id,
                PrPollStateInput {
                    caller: "merge_intent_test",
                    ci_required_state: ci,
                    review_required_state: "approved",
                    pr_mergeable_state: "mergeable",
                    pr_head_sha: Some(head),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    fn mark_head_reviewed_clean(&self, head_sha: &str) {
        let execution = self
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&self.candidate.work_item_id)
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let conn = self.db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &execution.id,
            &self.candidate.work_item_id,
            &ReviewVerdictInput {
                head_sha: Some(head_sha.to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            },
        )
        .unwrap();
    }

    async fn settle(&self) {
        settle_after_clean_probe(
            &self.db,
            &NoopExecutionPublisher,
            &self.candidate,
            &TestExecutor,
            &EquivalentRepair,
        )
        .await;
    }

    fn standing(&self) -> Option<MergeIntent> {
        self.db.active_merge_intent(&self.candidate.work_item_id, PR).unwrap()
    }

    fn on_card(&self) -> Option<MergeIntent> {
        match self.db.get_work_item(&self.candidate.work_item_id).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => task.merge_intent,
            other => panic!("expected a chore, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_deferred_conflict_ready_card_does_not_settle() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    f.db.update_task_pr_poll_state(
        id,
        PrPollStateInput {
            caller: "merge_intent_test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "conflicting",
            pr_head_sha: Some(APPROVED),
            ..Default::default()
        },
    )
    .unwrap();
    f.db.record_conflict_deferral(
        ConflictResolutionInsertInput::builder()
            .product_id(&f.candidate.product_id)
            .work_item_id(id)
            .pr_url(PR)
            .pr_number(42)
            .head_branch("feature")
            .base_branch("main")
            .head_sha_before(APPROVED)
            .build(),
    )
    .unwrap();
    match f.db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => {
            assert_eq!(task.review_section, Some(ReviewSection::Ready));
            assert!(task.conflict_resolution_deferred);
            assert!(!task.ready_for_review);
            let blocking = task
                .merge_blocking_state
                .as_ref()
                .expect("deferred conflict still shows a conflict badge");
            assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_CONFLICT);
        }
        other => panic!("expected a chore, got {other:?}"),
    }
    f.settle().await;
    assert!(
        f.standing().is_some(),
        "a deferred conflict in Ready is not mergeable, so the request stays standing"
    );
}

#[tokio::test]
async fn a_late_request_on_a_parked_row_is_not_settled_by_a_clean_probe() {
    let f = fixture(APPROVED);
    f.db.park_work_item_as_actor(&f.candidate.work_item_id, true, Some("pause merge"), "human")
        .unwrap();
    // Parking ends existing requests; model a request recorded by a
    // concurrent writer after the park, before the poller's confirmation.
    f.db.record_merge_intent(&f.candidate.work_item_id, PR, Some(APPROVED))
        .unwrap();
    assert!(f.standing().is_some());
    f.settle().await;
    assert!(f.standing().is_some());
    f.db.park_work_item_as_actor(&f.candidate.work_item_id, false, None, "human")
        .unwrap();
    f.probe(APPROVED, "success");
    f.settle().await;
    assert_eq!(f.standing().unwrap().automatic_merges, 0);
}

#[tokio::test]
async fn readiness_alone_never_creates_or_ends_a_request() {
    let f = fixture(APPROVED);
    f.settle().await;
    assert!(f.on_card().is_none());
}

#[tokio::test]
async fn a_live_submission_keeps_the_request_standing() {
    let f = fixture(APPROVED);
    f.db.record_merge_intent(&f.candidate.work_item_id, PR, Some(APPROVED))
        .unwrap();
    // GitHub accepted the request: the card is in Merging, not Ready.
    f.db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&f.candidate.work_item_id)
            .pr_url(PR)
            .head_sha(APPROVED)
            .build(),
        "{}",
    )
    .unwrap();
    f.settle().await;
    assert!(f.standing().is_some());
    // A lane demotion alone (armed auto-merge under red CI clears the
    // lane but not the submission) is still a live submission.
    f.db.set_task_merge_queue_state(&f.candidate.work_item_id, None, None)
        .unwrap();
    f.settle().await;
    assert!(f.standing().is_some());
}

#[tokio::test]
async fn a_request_waits_through_the_fix_and_resumes_once_it_lands() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    let requested = f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    // The merge queue rejected the PR on failed checks.
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
            [],
        )
        .unwrap();
    f.db.note_merge_intent_left_queue(id, PR, "failed_checks", boss_engine_utils::epoch_time::now_epoch_secs())
        .unwrap();
    f.settle().await;
    assert!(f.standing().is_some(), "the CI fix that is owed has not started");
    // CI remediation starts as `ci_watch` starts it: the attempt is
    // minted, the card is blocked, then unblocked for its revision.
    let attempt =
        f.db.insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger(format!("mq:{APPROVED}"))
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("merge_queue_rebounce")
                .before_commit_sha("queue-commit")
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_chore_blocked_ci_failure(id, PR, Some(&attempt.id)).unwrap();
    f.settle().await;
    assert!(f.standing().is_some(), "blocked on the CI failure being fixed");
    f.db.clear_chore_blocked_ci_failure(id, PR).unwrap();
    f.settle().await;
    assert!(f.standing().is_some(), "the fix attempt is still running");
    // The fix lands on a new head, which retires the queue-side attempt
    // the way the poller's reaper does, but required CI has not finished
    // on the new head yet.
    f.db.mark_ci_remediation_abandoned(&attempt.id, "merge_queue_trigger_superseded")
        .unwrap();
    f.probe(FIXED, "in_progress");
    f.settle().await;
    assert!(f.standing().is_some(), "CI is still running on the fixed head");
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE ci_remediations SET head_sha_after = ?1 WHERE id = ?2",
            [FIXED, &attempt.id],
        )
        .unwrap();
    f.probe(FIXED, "success");
    f.settle().await;
    assert!(f.standing().is_some());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.id, requested.id);
    assert_eq!(shown.status, MERGE_INTENT_ACTIVE);
    assert_eq!(shown.approved_head_sha.as_deref(), Some(APPROVED));
    assert_eq!(shown.decided_head_sha.as_deref(), Some(FIXED));
    assert_eq!(shown.automatic_merges, 1);
    f.settle().await;
    assert_eq!(f.on_card().unwrap().automatic_merges, 1);
}

#[tokio::test]
async fn a_request_removed_from_the_queue_by_hand_is_not_settled_again() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
            [],
        )
        .unwrap();
    f.db.note_merge_intent_left_queue(
        id,
        PR,
        "manual_removal",
        boss_engine_utils::epoch_time::now_epoch_secs(),
    )
    .unwrap();
    f.settle().await;
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_LAPSED);
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE)
    );
}

#[tokio::test]
async fn a_stale_owed_fix_with_no_attempt_ends_in_review() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
            [],
        )
        .unwrap();
    f.db.note_merge_intent_left_queue(id, PR, "failed_checks", boss_engine_utils::epoch_time::now_epoch_secs())
        .unwrap();
    assert!(f.standing().is_some());
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents
             SET fix_owed_since = CAST(CAST(strftime('%s','now') AS INTEGER) - 700 AS TEXT)
             WHERE work_item_id = ?1 AND status = 'active'",
            [id],
        )
        .unwrap();
    f.settle().await;
    assert!(f.standing().is_none());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_NO_DECISION));
    assert!(shown.detail.unwrap().contains("no CI fix was started"));
}

#[tokio::test]
async fn a_declined_ci_fix_ends_rather_than_waiting() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.db.set_ci_attempt_budget(id, Some(0)).unwrap();
    f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
            [],
        )
        .unwrap();
    f.db.note_merge_intent_left_queue(id, PR, "failed_checks", boss_engine_utils::epoch_time::now_epoch_secs())
        .unwrap();
    f.db.decline_owed_merge_intent_ci_fix(id, PR, crate::work::MergeIntentCiFixDecline::BudgetExhausted)
        .unwrap();
    f.settle().await;
    assert!(f.standing().is_none(), "nothing will mint a CI fix");
    assert_eq!(f.on_card().unwrap().status, MERGE_INTENT_NEEDS_REVIEW);
}

#[tokio::test]
async fn a_stale_owed_fix_ends_even_after_an_earlier_ci_attempt_finished() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    // A PR-branch CI fix that ran and finished after the request, before the
    // failed-checks dequeue that owes a second one.
    let earlier =
        f.db.insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger("earlier-head")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_ci_remediation_abandoned(&earlier.id, "done").unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
            [],
        )
        .unwrap();
    f.db.note_merge_intent_left_queue(id, PR, "failed_checks", boss_engine_utils::epoch_time::now_epoch_secs())
        .unwrap();
    // Order: request < earlier attempt < fix owed since < now - 600.
    let conn = f.db.connect().unwrap();
    conn.execute(
        "UPDATE merge_intents
         SET created_at = CAST(CAST(strftime('%s','now') AS INTEGER) - 2000 AS TEXT)
         WHERE work_item_id = ?1 AND status = 'active'",
        [id],
    )
    .unwrap();
    conn.execute(
        "UPDATE ci_remediations SET created_at = CAST(CAST(strftime('%s','now') AS INTEGER) - 1500 AS TEXT)",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE merge_intents
         SET fix_owed_since = CAST(CAST(strftime('%s','now') AS INTEGER) - 700 AS TEXT)
         WHERE work_item_id = ?1 AND status = 'active'",
        [id],
    )
    .unwrap();
    drop(conn);
    let standing = f.standing().unwrap();
    let remediation = f.db.merge_intent_remediation(&standing).unwrap();
    assert_eq!(remediation.ci_fixes, 1, "the earlier attempt postdates the request");
    assert!(remediation.fix_owed, "no attempt was minted for the dequeue");
    f.settle().await;
    assert!(f.standing().is_none());
    assert_eq!(f.on_card().unwrap().status, MERGE_INTENT_NEEDS_REVIEW);
}

#[tokio::test]
async fn a_standing_request_resumes_after_a_pure_rebase_conflict_fix() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    let requested = f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
            [],
        )
        .unwrap();
    let attempt =
        f.db.insert_conflict_resolution(
            ConflictResolutionInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .base_sha_at_trigger("base")
                .head_sha_before(APPROVED)
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_conflict_resolution_succeeded(&attempt.id, Some(FIXED))
        .unwrap();
    f.observe(FIXED, "success");
    let producer =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&producer.id],
        )
        .unwrap();
    f.db.record_skip_review_verdict(&producer.id, id, Some(FIXED), REVIEW_GATE_OUTCOME_SKIPPED_NOOP)
        .unwrap();
    f.settle().await;
    let shown = f.standing().unwrap();
    assert_eq!(shown.id, requested.id);
    assert_eq!(shown.status, MERGE_INTENT_ACTIVE);
    assert_eq!(shown.automatic_merges, 1);
    assert_eq!(shown.decided_head_sha.as_deref(), Some(FIXED));
}

fn repaired_fixture() -> Fixture {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    let attempt =
        f.db.insert_conflict_resolution(
            ConflictResolutionInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .head_sha_before(APPROVED)
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_conflict_resolution_succeeded(&attempt.id, Some(FIXED))
        .unwrap();
    f.probe(FIXED, "success");
    f
}

#[tokio::test]
async fn a_behavior_changing_repair_returns_to_review_with_files_and_reason() {
    struct BehaviorChange;
    #[async_trait::async_trait]
    impl boss_engine_merge_intent_review::RepairReview for BehaviorChange {
        async fn assess(
            &self,
            _: &str,
            approved: &str,
            repaired: &str,
        ) -> anyhow::Result<boss_engine_merge_intent_review::Decision> {
            assert_eq!((approved, repaired), (APPROVED, FIXED));
            Ok(boss_engine_merge_intent_review::Decision::NeedsReview(
                "Enrolls all drivers instead of the approved driver set. (experiments.rs)".into(),
            ))
        }
    }
    let f = repaired_fixture();
    settle_after_clean_probe(
        &f.db,
        &NoopExecutionPublisher,
        &f.candidate,
        &TestExecutor,
        &BehaviorChange,
    )
    .await;
    assert!(f.standing().is_none());
    assert!(
        f.db.get_active_github_merge_intent(&f.candidate.work_item_id, PR)
            .unwrap()
            .is_none()
    );
    let card = f.on_card().unwrap();
    assert_eq!(card.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        card.detail.as_deref(),
        Some("Review before merging: Enrolls all drivers instead of the approved driver set. (experiments.rs)")
    );
}

#[tokio::test]
async fn successful_repair_assessment_survives_a_check_wait_without_another_model_call() {
    struct Once(std::sync::atomic::AtomicUsize);
    #[async_trait::async_trait]
    impl boss_engine_merge_intent_review::RepairReview for Once {
        async fn assess(&self, _: &str, _: &str, _: &str) -> anyhow::Result<boss_engine_merge_intent_review::Decision> {
            assert_eq!(self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst), 0);
            Ok(boss_engine_merge_intent_review::Decision::Equivalent(
                "test.rs: Repairs a fixture without weakening assertions.".into(),
            ))
        }
    }
    struct Pending;
    #[async_trait::async_trait]
    impl DirectMergeExecutor for Pending {
        async fn execute(&self, _: &str) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
            Err(crate::merge_when_ready::WaitingForChecks { head_sha: FIXED.into() }.into())
        }
        async fn disarm(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }
    let f = repaired_fixture();
    let review = Once(std::sync::atomic::AtomicUsize::new(0));
    settle_after_clean_probe(&f.db, &NoopExecutionPublisher, &f.candidate, &Pending, &review).await;
    assert_eq!(f.standing().unwrap().decided_head_sha.as_deref(), Some(FIXED));
    assert_eq!(f.standing().unwrap().automatic_merges, 0);
    settle_after_clean_probe(&f.db, &NoopExecutionPublisher, &f.candidate, &TestExecutor, &review).await;
    assert_eq!(f.standing().unwrap().automatic_merges, 1);
}

#[tokio::test]
async fn unavailable_review_preserves_the_request_without_submitting() {
    struct Unavailable;
    #[async_trait::async_trait]
    impl boss_engine_merge_intent_review::RepairReview for Unavailable {
        async fn assess(&self, _: &str, _: &str, _: &str) -> anyhow::Result<boss_engine_merge_intent_review::Decision> {
            anyhow::bail!("GitHub did not return a complete comparison")
        }
    }
    let f = repaired_fixture();
    settle_after_clean_probe(
        &f.db,
        &NoopExecutionPublisher,
        &f.candidate,
        &TestExecutor,
        &Unavailable,
    )
    .await;
    assert_eq!(f.standing().unwrap().automatic_merges, 0);
    assert!(f.standing().unwrap().decided_head_sha.is_none());
    assert!(
        f.db.get_active_github_merge_intent(&f.candidate.work_item_id, PR)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_deferred_conflict_without_a_merge_request_labels_the_card_and_stays_ready() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.db.update_task_pr_poll_state(
        id,
        PrPollStateInput {
            caller: "merge_intent_test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "conflicting",
            pr_head_sha: Some(APPROVED),
            ..Default::default()
        },
    )
    .unwrap();
    f.db.record_conflict_deferral(
        ConflictResolutionInsertInput::builder()
            .product_id(&f.candidate.product_id)
            .work_item_id(id)
            .pr_url(PR)
            .pr_number(42)
            .head_branch("feature")
            .base_branch("main")
            .head_sha_before(APPROVED)
            .build(),
    )
    .unwrap();
    match f.db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => {
            assert_eq!(task.review_section, Some(ReviewSection::Ready));
            assert!(task.conflict_resolution_deferred);
            assert!(!task.ready_for_review);
            let blocking = task
                .merge_blocking_state
                .as_ref()
                .expect("deferred conflict without a merge request still has a badge");
            assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_CONFLICT);
            assert!(
                blocking.status_line.contains("resolution waits for a merge request"),
                "{}",
                blocking.status_line
            );
        }
        other => panic!("expected a chore, got {other:?}"),
    }
}

#[tokio::test]
async fn a_needs_review_card_stays_ready_with_an_informational_label() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    let intent = f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    f.db.end_merge_intent(
        &intent.id,
        &MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: MERGE_INTENT_REASON_NO_DECISION,
            detail: Some("Review the change, then merge again.".to_owned()),
            decided_head_sha: Some(APPROVED.to_owned()),
        },
    )
    .unwrap();
    match f.db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => {
            assert_eq!(task.review_section, Some(ReviewSection::Ready));
            assert!(task.ready_for_review);
            let blocking = task
                .merge_blocking_state
                .as_ref()
                .expect("needs_review still labels the card");
            assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_MERGE_BLOCKED);
        }
        other => panic!("expected a chore, got {other:?}"),
    }
}

#[tokio::test]
async fn queue_eviction_does_not_settle_while_ai_review_is_due() {
    for (label, expected_state) in [
        ("not_reviewed", AI_REVIEW_STATE_NOT_REVIEWED),
        ("review_queued", AI_REVIEW_STATE_REVIEW_QUEUED),
        ("reviewing", AI_REVIEW_STATE_REVIEWING),
        ("reviewed_with_findings", AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS),
    ] {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        match label {
            "not_reviewed" => {
                // An unknown PR head is still due for review (`not_reviewed`).
                // Observing a new SHA on an in-review card with no batch is
                // `review_not_required`, which Ready would still accept.
                f.db.connect()
                    .unwrap()
                    .execute("UPDATE tasks SET pr_head_sha = NULL WHERE id = ?1", [id])
                    .unwrap();
            }
            "review_queued" => {
                f.db.create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(id)
                        .kind(ExecutionKind::PrReview)
                        .status(ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            }
            "reviewing" => {
                let execution =
                    f.db.create_execution(
                        CreateExecutionInput::builder()
                            .work_item_id(id)
                            .kind(ExecutionKind::PrReview)
                            .status(ExecutionStatus::Ready)
                            .build(),
                    )
                    .unwrap();
                f.db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE work_executions SET status = 'running' WHERE id = ?1",
                        [&execution.id],
                    )
                    .unwrap();
            }
            "reviewed_with_findings" => {
                let execution =
                    f.db.create_execution(
                        CreateExecutionInput::builder()
                            .work_item_id(id)
                            .kind(ExecutionKind::PrReview)
                            .status(ExecutionStatus::Ready)
                            .build(),
                    )
                    .unwrap();
                f.db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                        [&execution.id],
                    )
                    .unwrap();
                let conn = f.db.connect().unwrap();
                WorkDb::insert_review_verdict_in_tx(
                    &conn,
                    &execution.id,
                    id,
                    &ReviewVerdictInput {
                        head_sha: Some(APPROVED.to_owned()),
                        findings_count: 1,
                        revision_warranted: true,
                        gate_outcome: REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
                    },
                )
                .unwrap();
            }
            other => panic!("unknown setup {other}"),
        }
        f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                [],
            )
            .unwrap();
        f.db.note_merge_intent_left_queue(
            id,
            PR,
            "merge_conflict",
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )
        .unwrap();
        match f.db.get_work_item(id).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => {
                assert_eq!(task.ai_review_state.as_deref(), Some(expected_state), "{label}");
                assert_eq!(task.review_section, Some(ReviewSection::Blocked), "{label}");
            }
            other => panic!("expected a chore, got {other:?}"),
        }
        f.settle().await;
        assert!(
            f.standing().is_some(),
            "{label}: queue rejection must not settle while AI review is still due"
        );
    }
}
