struct EquivalentReview;
#[async_trait::async_trait]
impl boss_engine_merge_intent_review::RepairReview for EquivalentReview {
    async fn assess(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<boss_engine_merge_intent_review::Decision, boss_engine_merge_intent_review::TransientFailure> {
        Ok(boss_engine_merge_intent_review::Decision::Equivalent(
            "Same behavior".into(),
        ))
    }
}

use super::*;
use crate::merge_when_ready::{DirectMergeSuccess, MergeNotAnswered};
use crate::work::{
    AI_REVIEW_STATE_NOT_REVIEWED, AI_REVIEW_STATE_REVIEW_QUEUED, AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS,
    AI_REVIEW_STATE_REVIEWING, CiRemediationInsertInput, ConflictResolutionInsertInput, CreateExecutionInput,
    CreateRevisionInput, ExecutionStatus, FakePrStateChecker, GithubMergeIntentInsertInput, PrOpenState,
    PrPollStateInput, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
    REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP, REVIEW_GATE_OUTCOME_SKIPPED_NOOP, ReviewVerdictInput, WorkItemPatch,
    WorkerPrCompletionTarget,
};
use async_trait::async_trait;
use boss_execution_contracts::NoopExecutionPublisher;
use boss_protocol::{
    CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, ExecutionKind, MERGE_BLOCKING_KIND_CONFLICT,
    MERGE_BLOCKING_KIND_MERGE_BLOCKED, MERGE_BLOCKING_KIND_RESOLVING_CONFLICT, MERGE_INTENT_ACTIVE,
    MERGE_INTENT_INVALIDATED, MERGE_INTENT_NEEDS_REVIEW, MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW,
    MERGE_INTENT_REASON_AWAITING_OWNER_DECISION, MERGE_INTENT_REASON_GITHUB_RETRY_EXHAUSTED,
    MERGE_INTENT_REASON_NON_REMEDIATION_REVISION, MERGE_INTENT_REASON_OWNER_DECLINED,
    MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE, OperatorAnswer, ProposalKind, ProposalState, QueueCiEvidence,
    QueueCiRun, RunDoneOutcome, RunDoneProposalPayload, WorkExecution,
};
use boss_work_db::test_support::TraceLog;
use std::sync::Mutex;

const PR: &str = "https://github.com/example/repo/pull/42";
const APPROVED: &str = "aaaaaaa1111111111111111111111111111111aa";
const FIXED: &str = "bbbbbbb2222222222222222222222222222222bb";
const RESOLVED: &str = "ccccccc3333333333333333333333333333333cc";

/// Stands in for GitHub: accepts or refuses a merge request and records
/// what it was asked, so a test can say exactly which merges were made.
#[derive(Default)]
struct FakeGitHub {
    /// The head each accepted or refused merge request was pinned to.
    merges: Mutex<Vec<String>>,
    disarms: Mutex<usize>,
    refuse_with: Mutex<Option<String>>,
    /// How many requests fail to get an answer before GitHub answers.
    unanswered: Mutex<u32>,
    /// Runs while GitHub is being called, before it answers.
    during_merge: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl FakeGitHub {
    fn merges(&self) -> Vec<String> {
        self.merges.lock().unwrap().clone()
    }
}

#[async_trait]
impl DirectMergeExecutor for FakeGitHub {
    async fn execute(&self, _: &str) -> anyhow::Result<DirectMergeSuccess> {
        anyhow::bail!("a re-request must be pinned to the head that was checked")
    }

    async fn execute_matching_head(&self, _: &str, head: Option<&str>) -> anyhow::Result<DirectMergeSuccess> {
        let head = head
            .expect("a re-request must be pinned to the head that was checked")
            .to_owned();
        self.merges.lock().unwrap().push(head.clone());
        if let Some(during) = self.during_merge.lock().unwrap().take() {
            during();
        }
        {
            let mut unanswered = self.unanswered.lock().unwrap();
            if *unanswered > 0 {
                *unanswered -= 1;
                return Err(anyhow::Error::new(MergeNotAnswered::new(
                    "Post \"https://api.github.com/graphql\": dial tcp: lookup api.github.com: no such host",
                )));
            }
        }
        match self.refuse_with.lock().unwrap().clone() {
            Some(message) => Err(anyhow::anyhow!(message)),
            None => Ok(DirectMergeSuccess { head_sha: head }),
        }
    }

    async fn disarm(&self, _: &str) -> anyhow::Result<()> {
        *self.disarms.lock().unwrap() += 1;
        Ok(())
    }
}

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
        review_fix_revisions: 0,
    }
}

/// A GitHub-native product with a verified repair receipt.
fn direct(remediation: MergeIntentRemediation) -> Facts {
    Facts {
        remediation,
        head_accounted_for: true,
        can_remerge: true,
        keep_minor_review_fix: false,
    }
}

/// A product the engine cannot re-request a merge for.
fn trunk(remediation: MergeIntentRemediation) -> Facts {
    Facts {
        remediation,
        head_accounted_for: true,
        can_remerge: false,
        keep_minor_review_fix: false,
    }
}

fn returned(outcome: Outcome) -> MergeIntentEnd {
    match outcome {
        Outcome::Return(end) => end,
        other => panic!("expected the request to end, got {other:?}"),
    }
}

fn asked_owner(outcome: Outcome) -> (Option<String>, String) {
    match outcome {
        Outcome::AskOwner { head, detail } => (head, detail),
        other => panic!("expected an owner confirmation decision, got {other:?}"),
    }
}

fn remerged(outcome: Outcome) -> (String, RemergeBasis) {
    match outcome {
        Outcome::Remerge { head, basis } => (head, basis),
        other => panic!("expected the merge to be requested again, got {other:?}"),
    }
}

#[test]
fn an_owed_fix_is_waited_for_whatever_the_heads_say() {
    let owed = MergeIntentRemediation {
        fix_owed: true,
        ..Default::default()
    };
    for facts in [direct(owed), trunk(owed)] {
        assert_eq!(decide(&intent(Some(APPROVED)), Some(APPROVED), facts), Outcome::Wait);
        assert_eq!(decide(&intent(Some(APPROVED)), Some(FIXED), facts), Outcome::Wait);
    }
    let still_fresh = MergeIntentRemediation {
        fix_owed: true,
        fix_owed_age_secs: Some(FIX_OWED_GIVE_UP_AFTER_SECS - 1),
        ..Default::default()
    };
    assert_eq!(
        decide(&intent(Some(APPROVED)), Some(APPROVED), direct(still_fresh)),
        Outcome::Wait
    );
}

#[test]
fn an_owed_fix_that_is_never_started_asks_owner_rather_than_dropping_silently() {
    let stale = MergeIntentRemediation {
        fix_owed: true,
        fix_owed_age_secs: Some(FIX_OWED_GIVE_UP_AFTER_SECS),
        ..Default::default()
    };
    let (head, detail) = asked_owner(decide(&intent(Some(APPROVED)), Some(APPROVED), direct(stale)));
    assert_eq!(head.as_deref(), Some(APPROVED));
    assert!(detail.contains("no CI fix was started"));
    let earlier_attempt = MergeIntentRemediation {
        fix_owed: true,
        fix_owed_age_secs: Some(FIX_OWED_GIVE_UP_AFTER_SECS),
        ci_fixes: 1,
        conflict_resolutions: 0,
        review_fix_revisions: 0,
    };
    let (head, detail) = asked_owner(decide(&intent(Some(APPROVED)), Some(APPROVED), direct(earlier_attempt)));
    assert_eq!(
        head.as_deref(),
        Some(APPROVED),
        "an earlier attempt does not satisfy the obligation"
    );
    assert!(detail.contains("no CI fix was started"));
}

#[test]
fn awaiting_delta_review_uses_repair_basis_for_a_later_accounted_head() {
    let mut standing = intent(Some(APPROVED));
    standing.reason = Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW.into());
    standing.decided_head_sha = Some(FIXED.to_owned());
    let facts = Facts {
        remediation: MergeIntentRemediation {
            ci_fixes: 2,
            review_fix_revisions: 1,
            ..Default::default()
        },
        head_accounted_for: true,
        can_remerge: true,
        keep_minor_review_fix: false,
    };
    assert_eq!(
        remerged(decide(&standing, Some(RESOLVED), facts)),
        (RESOLVED.to_owned(), RemergeBasis::Repair)
    );
    standing.reason = None;
    assert_eq!(
        remerged(decide(&standing, Some(RESOLVED), facts)),
        (RESOLVED.to_owned(), RemergeBasis::ReviewFix)
    );
}

#[test]
fn verified_repairs_reach_continuation_with_the_checked_head() {
    for remediation in [fixes(1, 0), fixes(0, 2), fixes(1, 1)] {
        for (head, basis) in [(APPROVED, RemergeBasis::Unchanged), (FIXED, RemergeBasis::Repair)] {
            assert_eq!(
                remerged(decide(&intent(Some(APPROVED)), Some(head), direct(remediation))),
                (head.to_owned(), basis)
            );
        }
    }
}

#[test]
fn a_pr_changed_with_no_fix_to_account_for_it_needs_review() {
    // A clean review does not make someone else's push the engine's fix.
    for facts in [direct(fixes(0, 0)), trunk(fixes(0, 0))] {
        let end = returned(decide(&intent(Some(APPROVED)), Some(FIXED), facts));
        assert_eq!(end.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(end.reason, MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION);
    }
}

#[test]
fn a_request_is_merged_again_only_so_many_times() {
    let mut spent = intent(Some(APPROVED));
    spent.automatic_merges = MAX_AUTOMATIC_MERGES;
    for (head, facts) in [(APPROVED, direct(fixes(1, 0))), (FIXED, direct(fixes(1, 0)))] {
        spent.decided_head_sha = Some(head.to_owned());
        let end = returned(decide(&spent, Some(head), facts));
        assert_eq!(end.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(end.reason, MERGE_INTENT_REASON_REMERGE_LIMIT);
        assert!(end.detail.unwrap().contains("3 times"));
    }
    // New verified repairs may reach semantic review even after the old head hit its cap.
    remerged(decide(&spent, Some(RESOLVED), direct(fixes(1, 0))));
    let mut one_left = intent(Some(APPROVED));
    one_left.automatic_merges = MAX_AUTOMATIC_MERGES - 1;
    remerged(decide(&one_left, Some(FIXED), direct(fixes(1, 0))));
}

#[test]
fn a_product_the_engine_cannot_merge_for_returns_to_review() {
    for remediation in [fixes(0, 0), fixes(1, 0)] {
        let end = returned(decide(&intent(Some(APPROVED)), Some(APPROVED), trunk(remediation)));
        assert_eq!(end.status, MERGE_INTENT_LAPSED);
        assert_eq!(end.reason, MERGE_INTENT_REASON_ATTEMPT_ENDED);
    }
}

#[test]
fn an_accounted_repair_is_compared_even_when_the_engine_cannot_merge() {
    assert_eq!(
        remerged(decide(&intent(Some(APPROVED)), Some(FIXED), trunk(fixes(0, 2)))),
        (FIXED.to_owned(), RemergeBasis::Repair)
    );
    assert_eq!(
        remerged(decide(&intent(Some(APPROVED)), Some(FIXED), trunk(fixes(1, 1)))),
        (FIXED.to_owned(), RemergeBasis::Repair)
    );
}

#[test]
fn a_head_that_cannot_be_compared_waits_for_observation_or_asks_owner() {
    let (head, detail) = asked_owner(decide(&intent(None), Some(FIXED), direct(fixes(1, 0))));
    assert_eq!(head.as_deref(), Some(FIXED));
    assert!(detail.contains("could not be confirmed unchanged"));

    for approved in [Some(APPROVED), None] {
        assert_eq!(
            decide(&intent(approved), None, direct(fixes(1, 0))),
            Outcome::Wait,
            "transiently missing current_head must keep the intent waiting"
        );
    }
}

struct Fixture {
    db: WorkDb,
    candidate: PendingMergeCheck,
    github: FakeGitHub,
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
        github: FakeGitHub::default(),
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
            &self.github,
            &EquivalentReview,
        )
        .await;
    }

    async fn settle_recording(&self) -> Vec<(String, String, String)> {
        let publisher = boss_execution_contracts::test_doubles::RecordingPublisher::default();
        settle_after_clean_probe(&self.db, &publisher, &self.candidate, &self.github, &EquivalentReview).await;
        publisher.events.lock().await.clone()
    }

    fn make_merge_retry_due(&self) {
        let Some(intent) = self.standing() else {
            return;
        };
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE merge_github_retries SET next_retry_at = 0 WHERE intent_id = ?1",
                [&intent.id],
            )
            .unwrap();
    }

    fn open_decision_chores(&self) -> Vec<Task> {
        let tree = self.db.get_work_tree(&self.candidate.product_id).unwrap();
        tree.chores
            .into_iter()
            .filter(|c| {
                crate::work::merge_intent_decision::is_merge_intent_decision_item(c)
                    && c.status == crate::work::TaskStatus::Blocked
                    && c.blocked_reason.as_deref() == Some("awaiting_operator_answer")
            })
            .collect()
    }

    /// A merge request for `head` that GitHub accepted a moment ago, so
    /// fixes started afterwards count as made for it.
    fn request_accepted(&self, head: &str) -> MergeIntent {
        let id = &self.candidate.work_item_id;
        self.db
            .record_github_merge_intent(
                GithubMergeIntentInsertInput::builder()
                    .work_item_id(id)
                    .pr_url(PR)
                    .head_sha(head)
                    .build(),
                "{}",
            )
            .unwrap();
        let intent = self.db.record_merge_intent(id, PR, Some(head)).unwrap();
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 2",
                [],
            )
            .unwrap();
        intent
    }

    /// The submission left GitHub's queue without merging, as the poller
    /// records it once the timeline and the next probe say so.
    fn attempt_ended(&self) {
        let id = &self.candidate.work_item_id;
        self.db.retire_github_merge_intent(id, PR, "dequeued").unwrap();
        self.db.set_task_merge_queue_state(id, None, None).unwrap();
    }

    fn task(&self) -> Task {
        match self.db.get_work_item(&self.candidate.work_item_id).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => task,
            other => panic!("expected a chore, got {other:?}"),
        }
    }

    /// A revision of the item, created the way its `created_via` source
    /// creates one.
    fn revision(&self, created_via: &str) -> Task {
        self.db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&self.candidate.work_item_id)
                    .description(format!("Follow-up from {created_via}"))
                    .created_via(created_via)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap()
    }

    /// The revision's worker pushed and stopped.
    fn deliver(&self, revision: &Task) {
        self.db
            .connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
            .unwrap();
    }

    /// A live execution for the revision, as dispatch leaves it before Stop.
    fn start_running(&self, revision: &Task) -> WorkExecution {
        self.db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap()
    }

    /// The revision's worker pushed `head` and stopped: the push is
    /// recorded on the revision's execution the way a worker's pull
    /// request completion records it, including filling an attempt that
    /// already went terminal with no produced head.
    fn deliver_pushing(&self, revision: &Task, head: &str) {
        let execution = self.start_running(revision);
        self.finish_pushing(&execution, revision, head);
    }

    fn finish_pushing(&self, execution: &WorkExecution, revision: &Task, head: &str) {
        self.db
            .record_worker_pr_completion(
                &execution.id,
                PR,
                Some(head),
                None,
                WorkerPrCompletionTarget::InReview,
                None,
            )
            .unwrap();
        self.deliver(revision);
    }

    /// The review gate declined to review `head` for `gate_outcome`.
    fn skip_review(&self, head: &str, gate_outcome: &'static str) {
        let producer = self
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&self.candidate.work_item_id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
                [&producer.id],
            )
            .unwrap();
        self.db
            .record_skip_review_verdict(&producer.id, &self.candidate.work_item_id, Some(head), gate_outcome)
            .unwrap();
    }

    /// The submission GitHub holds for the item, if the engine has one.
    fn submitted_head(&self) -> Option<String> {
        self.db
            .get_active_github_merge_intent(&self.candidate.work_item_id, PR)
            .unwrap()
            .map(|intent| intent.head_sha)
    }

    fn standing(&self) -> Option<MergeIntent> {
        self.db.active_merge_intent(&self.candidate.work_item_id, PR).unwrap()
    }

    fn on_card(&self) -> Option<MergeIntent> {
        self.task().merge_intent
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
            assert_eq!(task.review_section, None);
            assert_eq!(task.merge_queue_state.as_deref(), Some("merge_requested"));
            assert!(task.conflict_resolution_deferred);
            assert!(!task.ready_for_review);
            let blocking = task
                .merge_blocking_state
                .as_ref()
                .expect("a conflict under a merge request still shows a badge");
            assert_eq!(blocking.kind, MERGE_BLOCKING_KIND_RESOLVING_CONFLICT);
        }
        other => panic!("expected a chore, got {other:?}"),
    }
    f.settle().await;
    assert!(
        f.standing().is_some(),
        "a deferred conflict is not mergeable, so the request stays standing in Merging"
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
async fn a_needs_review_card_requests_owner_review_with_a_visible_action() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    let intent = f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    f.db.end_merge_intent(
        &intent.id,
        &MergeIntentEnd {
            status: MERGE_INTENT_NEEDS_REVIEW,
            reason: MERGE_INTENT_REASON_OWNER_DECLINED,
            detail: Some("Review the change, then merge again.".to_owned()),
            decided_head_sha: Some(APPROVED.to_owned()),
        },
    )
    .unwrap();
    match f.db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => {
            assert_eq!(task.review_section, Some(ReviewSection::Ready));
            assert_eq!(
                task.review_blocked_reason.as_deref(),
                Some("Review the change, then merge again.")
            );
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
    assert!(f.github.merges().is_empty(), "a parked item is never merged");
    f.db.park_work_item_as_actor(&f.candidate.work_item_id, false, None, "human")
        .unwrap();
    f.probe(APPROVED, "success");
    f.settle().await;
    assert!(
        f.github.merges().is_empty(),
        "unparking without a repair does not restart a merge"
    );
    assert!(f.standing().is_none());
    assert_eq!(
        f.on_card().unwrap().reason.as_deref(),
        Some(MERGE_INTENT_REASON_ATTEMPT_ENDED)
    );
}

#[tokio::test]
async fn readiness_alone_never_creates_or_ends_a_request() {
    let f = fixture(APPROVED);
    f.settle().await;
    assert!(f.on_card().is_none());
    assert!(
        f.github.merges().is_empty(),
        "a ready card with no request is not merged"
    );
}

fn park_trunk_intent_for_conflict(f: &Fixture) {
    f.db.set_product_merge_mechanism(&f.candidate.product_id, Some("trunk_queue"))
        .unwrap();
    f.db.insert_trunk_merge_intent(
        crate::work::TrunkMergeIntentInsertInput::builder()
            .work_item_id(f.candidate.work_item_id.clone())
            .pr_url(PR)
            .pr_number(42)
            .repo("example/repo")
            .target_branch("main")
            .initial_trunk_state(crate::work::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            .build(),
    )
    .unwrap()
    .expect("the first intent for the item");
}

/// Trunk rejected the PR for a conflict, nothing is resolving it any more and
/// the PR reads mergeable. On the rejected head the engine owes the request a
/// fix. A head that moved without one ends the request by the ordinary head
/// rule and drops the parked submission, as both did before the switch.
#[tokio::test]
async fn a_queue_parked_request_with_nothing_resolving_it_is_owed_a_fix() {
    for (engine_owned, head, ended) in [
        (true, APPROVED, None),
        (true, FIXED, Some(MERGE_INTENT_NEEDS_REVIEW)),
        (false, APPROVED, Some(MERGE_INTENT_LAPSED)),
        (false, FIXED, Some(MERGE_INTENT_NEEDS_REVIEW)),
    ] {
        let f = fixture(APPROVED);
        let id = &f.candidate.work_item_id;
        f.db.set_merge_conflict_engine_owned(engine_owned).unwrap();
        f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
        park_trunk_intent_for_conflict(&f);
        f.probe(head, "success");

        f.settle().await;

        let status = f.on_card().expect("the request stays on the card").status;
        assert_eq!(status, ended.unwrap_or(MERGE_INTENT_ACTIVE));
        let stands = ended.is_none();
        assert_eq!(f.standing().is_some(), stands);
        assert_eq!(f.db.owed_merge_conflict_fix(id).unwrap().is_some(), stands);
        assert_eq!(f.db.get_active_trunk_merge_intent(id).unwrap().is_some(), stands);
    }
}

/// A Merge press on a queue-parked PR claims the request while it settles
/// the parked submission. A background settle that lands inside that
/// window (after the press recorded the request, before it acted on the
/// parked submission) must leave both alone, and settle normally once the
/// claim is lifted.
#[tokio::test]
async fn a_background_settle_leaves_a_claimed_parked_request_alone() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    park_trunk_intent_for_conflict(&f);
    let claimed = f.db.record_claimed_merge_intent(id, PR).unwrap();
    let guard = track_parked_request_claim(&claimed.id);
    f.probe(APPROVED, "success");

    // Interleaving point: the background pass runs between the claim and
    // the press's own settlement of the parked submission while the
    // in-process guard is held.
    f.settle().await;
    assert!(f.standing().is_some(), "the claimed request stands");
    assert!(
        f.db.get_active_trunk_merge_intent(id).unwrap().is_some(),
        "the parked submission the press is resuming is not retired"
    );

    // The press finishes and lifts the claim; ordinary settlement resumes.
    drop(guard);
    assert!(f.db.release_merge_intent_claim(&claimed.id).unwrap());
    assert!(f.db.owed_merge_conflict_fix(id).unwrap().is_none());
    f.settle().await;
    assert!(f.standing().is_some());
    assert!(f.db.owed_merge_conflict_fix(id).unwrap().is_some());
}

#[tokio::test]
async fn a_queue_parked_request_is_kept_while_a_resolution_is_live() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    park_trunk_intent_for_conflict(&f);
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
    .unwrap();

    f.settle().await;

    assert!(f.standing().is_some(), "the resolution's landing resubmits the PR");
    assert!(f.db.get_active_trunk_merge_intent(id).unwrap().is_some());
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
    assert!(f.github.merges().is_empty(), "the live submission owns the merge");
}

#[tokio::test]
async fn a_request_waits_through_the_fix_and_is_merged_again_once_it_lands() {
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
    f.db.note_merge_intent_left_queue_at_head(
        id,
        PR,
        "failed_checks",
        boss_engine_utils::epoch_time::now_epoch_secs(),
        None,
    )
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
    let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id));
    f.db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
        .unwrap();
    f.db.clear_chore_blocked_ci_failure(id, PR).unwrap();
    f.settle().await;
    assert!(f.standing().is_some(), "the fix attempt is still running");
    // The fix lands on a new head, which retires the queue-side attempt
    // the way the poller's reaper does (abandoned as superseded, never
    // succeeded), but required CI has not finished on the new head yet.
    f.deliver_pushing(&revision, FIXED);
    f.db.mark_ci_remediation_abandoned(&attempt.id, "merge_queue_trigger_superseded")
        .unwrap();
    assert_eq!(
        f.db.get_ci_remediation(&attempt.id)
            .unwrap()
            .unwrap()
            .head_sha_after
            .as_deref(),
        Some(FIXED),
        "the reaper's retirement keeps the head the fix pushed"
    );
    f.probe(FIXED, "in_progress");
    f.settle().await;
    assert!(f.standing().is_some(), "CI is still running on the fixed head");
    assert!(f.github.merges().is_empty(), "nothing is merged until the fix is green");
    // Green, and the automatic review of the fixed head found nothing.
    f.probe(FIXED, "success");
    f.settle().await;
    assert_eq!(f.github.merges(), [FIXED], "requested again, pinned to the fixed head");
    let shown = f.on_card().unwrap();
    assert_eq!(shown.id, requested.id, "the same request, on its next attempt");
    assert_eq!(shown.status, MERGE_INTENT_ACTIVE);
    assert_eq!(shown.approved_head_sha.as_deref(), Some(APPROVED));
    assert_eq!(shown.decided_head_sha.as_deref(), Some(FIXED));
    assert_eq!(shown.automatic_merges, 1);
    assert_eq!(f.submitted_head().as_deref(), Some(FIXED));
    assert_eq!(f.task().merge_queue_state.as_deref(), Some("queued"), "back in Merging");
    // Settling again changes nothing: the new submission is live.
    f.settle().await;
    assert_eq!(f.github.merges().len(), 1);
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
    f.db.note_merge_intent_left_queue_at_head(
        id,
        PR,
        "manual_removal",
        boss_engine_utils::epoch_time::now_epoch_secs(),
        None,
    )
    .unwrap();
    f.settle().await;
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_LAPSED);
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE)
    );
    assert!(
        f.github.merges().is_empty(),
        "a request someone took back is not merged"
    );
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
        f.db.note_merge_intent_left_queue_at_head(
            id,
            PR,
            "merge_conflict",
            boss_engine_utils::epoch_time::now_epoch_secs(),
            None,
        )
        .unwrap();
        match f.db.get_work_item(id).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => {
                assert_eq!(task.ai_review_state.as_deref(), Some(expected_state), "{label}");
                assert_eq!(task.review_section, None, "{label}");
                assert_eq!(task.merge_queue_state.as_deref(), Some("merge_requested"), "{label}");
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
    f.db.note_merge_intent_left_queue_at_head(
        id,
        PR,
        "failed_checks",
        boss_engine_utils::epoch_time::now_epoch_secs(),
        None,
    )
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
    let standing = f.standing().expect("intent stays held awaiting owner decision");
    assert_eq!(
        standing.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    assert!(standing.detail.as_deref().unwrap().contains("no CI fix was started"));
    let open = f.open_decision_chores();
    assert_eq!(open.len(), 1);
    let decision_id = open[0].id.clone();

    // Repeated settle passes without an answer must preserve the active intent
    // and open question without ending or remerging.
    for _ in 0..2 {
        f.settle().await;
        let still_standing = f.standing().expect("unanswered hold must survive later settles");
        assert_eq!(still_standing.id, standing.id);
        assert_eq!(
            still_standing.reason.as_deref(),
            Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
        );
        let still_open = f.open_decision_chores();
        assert_eq!(still_open.len(), 1);
        assert_eq!(still_open[0].id, decision_id);
        assert!(f.github.merges().is_empty());
    }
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
    f.db.note_merge_intent_left_queue_at_head(
        id,
        PR,
        "failed_checks",
        boss_engine_utils::epoch_time::now_epoch_secs(),
        None,
    )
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
    f.db.note_merge_intent_left_queue_at_head(
        id,
        PR,
        "failed_checks",
        boss_engine_utils::epoch_time::now_epoch_secs(),
        None,
    )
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
    let standing = f.standing().expect("intent stays held awaiting owner decision");
    assert_eq!(
        standing.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    let open = f.open_decision_chores();
    assert_eq!(open.len(), 1);
    let decision_id = open[0].id.clone();

    // Repeated settle passes without an answer must keep the hold and open question.
    for _ in 0..2 {
        f.settle().await;
        let still_standing = f.standing().expect("unanswered hold must survive later settles");
        assert_eq!(still_standing.id, standing.id);
        assert_eq!(
            still_standing.reason.as_deref(),
            Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
        );
        let still_open = f.open_decision_chores();
        assert_eq!(still_open.len(), 1);
        assert_eq!(still_open[0].id, decision_id);
        assert!(f.github.merges().is_empty());
    }
}

#[tokio::test]
async fn a_stale_owed_fix_hold_survives_repeated_settles_with_prior_same_head_repair() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.db.record_merge_intent(id, PR, Some(APPROVED)).unwrap();
    // An earlier successful CI repair on the same head (`APPROVED`) accounts for
    // `APPROVED`, before a later failed-checks dequeue leaves an unfulfilled owed fix.
    let earlier =
        f.db.insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger(APPROVED)
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_ci_remediation_succeeded(&earlier.id, Some(APPROVED)).unwrap();
    f.db.note_merge_intent_left_queue_at_head(
        id,
        PR,
        "failed_checks",
        boss_engine_utils::epoch_time::now_epoch_secs() - 800,
        None,
    )
    .unwrap();
    let conn = f.db.connect().unwrap();
    conn.execute(
        "UPDATE merge_intents
         SET created_at = CAST(CAST(strftime('%s','now') AS INTEGER) - 2000 AS TEXT),
             fix_owed_since = CAST(CAST(strftime('%s','now') AS INTEGER) - 700 AS TEXT),
             last_dequeue_at = CAST(strftime('%s','now') AS INTEGER) - 1800
         WHERE work_item_id = ?1 AND status = 'active'",
        [id],
    )
    .unwrap();
    conn.execute(
        "UPDATE ci_remediations
         SET created_at = CAST(CAST(strftime('%s','now') AS INTEGER) - 1500 AS TEXT),
             finished_at = CAST(CAST(strftime('%s','now') AS INTEGER) - 1400 AS TEXT)
         WHERE id = ?1",
        [&earlier.id],
    )
    .unwrap();
    drop(conn);

    let standing = f.standing().unwrap();
    assert!(
        f.db.merge_intent_repaired_head(&standing, APPROVED).unwrap(),
        "prior same-head successful repair must account for APPROVED"
    );

    f.settle().await;
    let held = f.standing().expect("intent stays held awaiting owner decision");
    assert_eq!(held.id, standing.id);
    assert_eq!(
        held.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    let open = f.open_decision_chores();
    assert_eq!(open.len(), 1);
    let decision_id = open[0].id.clone();
    assert!(f.github.merges().is_empty());

    // Without an answer, later settle passes must NOT remerge or retire the question.
    for _ in 0..2 {
        f.settle().await;
        let still_held = f.standing().expect("hold must not end or remerge without answer");
        assert_eq!(still_held.id, standing.id);
        assert_eq!(
            still_held.reason.as_deref(),
            Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
        );
        let still_open = f.open_decision_chores();
        assert_eq!(still_open.len(), 1);
        assert_eq!(still_open[0].id, decision_id);
        assert!(f.github.merges().is_empty());
    }
}

#[tokio::test]
async fn a_standing_request_is_merged_again_after_a_pure_rebase_conflict_fix() {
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
    // The review gate skipped the push: nothing changed but the base.
    f.skip_review(FIXED, REVIEW_GATE_OUTCOME_SKIPPED_NOOP);
    f.settle().await;
    assert_eq!(f.github.merges(), [FIXED]);
    let shown = f.on_card().unwrap();
    assert_eq!(shown.id, requested.id);
    assert_eq!(shown.status, MERGE_INTENT_ACTIVE);
    assert_eq!(shown.decided_head_sha.as_deref(), Some(FIXED));
    assert_eq!(shown.automatic_merges, 1);
}

/// The whole of what went wrong on mono#3949 up to the point the review
/// asked for changes: Merge is clicked on a PR with a deferred conflict,
/// a worker resolves the conflict, CI fails on the result and a worker
/// fixes it. GitHub auto-merge is turned off while the workers push, and
/// the merge is requested again once the fixed head is green, mergeable
/// and cleared by the automatic review. Every step is in the log.
#[tokio::test]
async fn a_merge_request_survives_a_conflict_revision_and_a_ci_fix_and_is_merged_again() {
    let log = TraceLog::default();
    let _guard = log.install();
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    let requested = f.request_accepted(APPROVED);

    // The conflict is released to the resolver, which hands it to a worker.
    f.db.mark_chore_blocked_merge_conflict(id, PR).unwrap();
    let conflict =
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
    assert_eq!(f.task().merge_queue_state.as_deref(), Some("resolving_conflicts"));
    let conflict_revision = f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{}", conflict.id));
    f.db.set_conflict_resolution_revision_task_id(&conflict.id, &conflict_revision.id)
        .unwrap();
    assert!(
        log.has(&[
            "merge intent: request kept; its merge attempt was stopped",
            "Conflict resolution needs a revision",
            "github_auto_merge_disarm_queued=true",
        ]),
        "the stop that turns auto-merge off says why, and that the request is kept"
    );
    assert!(log.has(&[
        "merge intent: request kept; an automatic fix revision started for it",
        CREATED_VIA_MERGE_CONFLICT_PREFIX,
    ]));

    // The poller turns GitHub auto-merge off: a worker is about to push
    // a conflict resolution nobody has reviewed.
    assert!(f.db.merge_disarm_pending(id, PR).unwrap());
    crate::merge_when_ready::disarm_stopped_merge(&f.db, &NoopExecutionPublisher, &f.candidate, &f.github).await;
    assert_eq!(*f.github.disarms.lock().unwrap(), 1);
    assert!(!f.db.merge_disarm_pending(id, PR).unwrap());
    assert!(
        log.has(&[
            "GitHub auto-merge turned off for a stopped merge attempt",
            "Conflict resolution needs a revision",
            "merge_request_standing=true",
        ]),
        "the disarm names its cause"
    );
    assert_eq!(
        f.standing().unwrap().id,
        requested.id,
        "the request outlives the attempt"
    );

    // The worker resolves the conflict; CI fails on the result.
    // It retires the way the poller retires it on a clean probe, which
    // records no head of its own: the head comes from what the worker's
    // revision pushed.
    f.deliver_pushing(&conflict_revision, RESOLVED);
    f.observe(RESOLVED, "fail");
    f.db.clear_resolved_pr_signal(id, PR, false).unwrap();
    assert_eq!(
        f.db.get_conflict_resolution(&conflict.id)
            .unwrap()
            .unwrap()
            .head_sha_after
            .as_deref(),
        Some(RESOLVED),
        "retiring the conflict records the head its fix pushed"
    );
    f.settle().await;
    let ci_fix =
        f.db.insert_ci_remediation(
            CiRemediationInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .head_sha_at_trigger(RESOLVED)
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_chore_blocked_ci_failure(id, PR, Some(&ci_fix.id)).unwrap();
    let ci_revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{}", ci_fix.id));
    f.db.set_ci_remediation_revision_task_id(&ci_fix.id, &ci_revision.id)
        .unwrap();
    f.db.clear_chore_blocked_ci_failure(id, PR).unwrap();
    f.settle().await;
    assert!(f.github.merges().is_empty(), "nothing is merged while a fix is running");
    assert_eq!(f.standing().unwrap().id, requested.id);

    // The CI fix lands: green, mergeable, and reviewed clean.
    f.deliver_pushing(&ci_revision, FIXED);
    f.probe(FIXED, "success");
    f.db.clear_resolved_pr_signal(id, PR, true).unwrap();
    assert_eq!(
        f.db.get_ci_remediation(&ci_fix.id)
            .unwrap()
            .unwrap()
            .head_sha_after
            .as_deref(),
        Some(FIXED),
        "retiring the CI fix records the head its fix pushed"
    );
    crate::merge_when_ready::resume_after_conflict(&f.db, &NoopExecutionPublisher, &f.candidate, &f.github).await;
    f.settle().await;

    assert_eq!(
        f.github.merges(),
        [FIXED],
        "one merge, pinned to the head that was checked"
    );
    assert_eq!(f.submitted_head().as_deref(), Some(FIXED));
    assert_eq!(f.task().merge_queue_state.as_deref(), Some("queued"), "back in Merging");
    let standing = f.standing().unwrap();
    assert_eq!(standing.id, requested.id);
    assert_eq!(standing.approved_head_sha.as_deref(), Some(APPROVED));
    assert_eq!(standing.decided_head_sha.as_deref(), Some(FIXED));
    assert_eq!(standing.automatic_merges, 1);
    assert!(
        log.has(&[
            "merge intent: item is mergeable again; request kept and merge requested again",
            "repair",
            FIXED,
        ]),
        "the re-request is logged with its reason"
    );
    f.settle().await;
    assert_eq!(f.github.merges().len(), 1, "the new submission owns the merge");
}

/// Retirement can run as soon as the push is visible, before Stop marks
/// the revision's execution completed. Completing afterwards still fills
/// the hop, and the standing request is merged again.
#[tokio::test]
async fn a_conflict_retired_before_the_revision_finishes_still_remerges() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let conflict =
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
    let revision = f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{}", conflict.id));
    f.db.set_conflict_resolution_revision_task_id(&conflict.id, &revision.id)
        .unwrap();
    let execution = f.start_running(&revision);
    f.db.clear_resolved_pr_signal(id, PR, false).unwrap();
    assert_eq!(
        f.db.get_conflict_resolution(&conflict.id)
            .unwrap()
            .unwrap()
            .head_sha_after
            .as_deref(),
        None,
        "retirement before Stop has no produced head yet"
    );
    f.finish_pushing(&execution, &revision, FIXED);
    assert_eq!(
        f.db.get_conflict_resolution(&conflict.id)
            .unwrap()
            .unwrap()
            .head_sha_after
            .as_deref(),
        Some(FIXED),
        "completion fills the hop from this execution's delivery"
    );
    f.probe(FIXED, "success");
    f.settle().await;
    assert_eq!(f.github.merges(), [FIXED]);
}

/// The merge-queue reaper can abandon the attempt on the pushed head while
/// the revision is still running. Completing afterwards still fills the hop.
#[tokio::test]
async fn a_reaper_abandon_before_the_revision_finishes_still_remerges() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.request_accepted(APPROVED);
    f.attempt_ended();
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
    let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id));
    f.db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
        .unwrap();
    let execution = f.start_running(&revision);
    f.db.mark_ci_remediation_abandoned(&attempt.id, "merge_queue_trigger_superseded")
        .unwrap();
    assert_eq!(
        f.db.get_ci_remediation(&attempt.id)
            .unwrap()
            .unwrap()
            .head_sha_after
            .as_deref(),
        None,
        "the reaper ran before the revision recorded a head"
    );
    f.finish_pushing(&execution, &revision, FIXED);
    assert_eq!(
        f.db.get_ci_remediation(&attempt.id)
            .unwrap()
            .unwrap()
            .head_sha_after
            .as_deref(),
        Some(FIXED)
    );
    f.probe(FIXED, "success");
    f.settle().await;
    assert_eq!(f.github.merges(), [FIXED]);
}

/// An outside push between this execution's delivery and a later teardown
/// snapshot is not absorbed into the hop. Settling at that later head
/// does not re-merge automatically.
#[tokio::test]
async fn an_outside_push_after_the_fix_is_not_absorbed_into_it() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let conflict =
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
    let revision = f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{}", conflict.id));
    f.db.set_conflict_resolution_revision_task_id(&conflict.id, &revision.id)
        .unwrap();
    let execution = f.start_running(&revision);
    f.finish_pushing(&execution, &revision, FIXED);
    f.db.clear_resolved_pr_signal(id, PR, false).unwrap();
    assert_eq!(
        f.db.get_conflict_resolution(&conflict.id)
            .unwrap()
            .unwrap()
            .head_sha_after
            .as_deref(),
        Some(FIXED),
        "the attempt keeps the head this execution pushed"
    );
    f.probe(OUTSIDE, "success");
    f.settle().await;
    assert!(f.github.merges().is_empty(), "an outside push is not merged as a fix");
    let shown = f.on_card().unwrap();
    assert!(f.standing().is_none());
    assert!(shown.detail.as_ref().unwrap().contains("(aaaaaaa → ddddddd)"));
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
}

/// A verified rebounce delivery is a hop in the chain. A later conflict
/// fix on that head still re-merges.
#[tokio::test]
async fn a_verified_requeue_hop_then_another_fix_still_remerges() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.request_accepted(APPROVED);
    f.attempt_ended();
    const QUEUE: &str = "cccccccccccccccccccccccccccccccccccccccc";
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
                .failed_checks(r#"[{"name":"bazel-build-test","target_url":"https://buildkite.com/example/1"}]"#)
                .failure_kind("merge_queue_rebounce")
                .before_commit_sha(QUEUE)
                .build(),
        )
        .unwrap()
        .unwrap();
    let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id));
    f.db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
        .unwrap();
    let execution = f.start_running(&revision);
    let now = chrono::DateTime::from_timestamp(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64),
        0,
    )
    .unwrap()
    .to_rfc3339();
    let payload = RunDoneProposalPayload {
        outcome: RunDoneOutcome::Delivered,
        summary: "Verified and requeued".into(),
        question: None,
        queue_ci_evidence: Some(
            QueueCiEvidence::builder()
                .main_sha("dddddddddddddddddddddddddddddddddddddddd")
                .verified_head_sha(FIXED)
                .queue_sha(QUEUE)
                .queue_base_sha("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
                .runs(vec![QueueCiRun {
                    check_name: "bazel-build-test".into(),
                    source_url: "https://buildkite.com/example/1".into(),
                    command: "bazel test //tools/boss/engine/core:engine_lib_test".into(),
                    exit_code: 0,
                    output: "passed".into(),
                    coverage: "whole job".into(),
                }])
                .queue_entry_id("MQE_receipt")
                .queue_entry_enqueued_at(now)
                .build(),
        ),
        superseded_by: None,
    };
    let applied =
        f.db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
            execution_id: &execution.id,
            work_item_id: &revision.id,
            kind: ProposalKind::RunDone,
            payload_json: &serde_json::to_string(&payload).unwrap(),
            idempotency_key: "verified-requeue",
        })
        .unwrap()
        .unwrap()
        .proposal;
    assert_eq!(
        applied.state,
        ProposalState::Applied,
        "{}",
        applied.decision_reason.unwrap_or_default()
    );
    assert_eq!(
        f.db.get_ci_remediation(&attempt.id)
            .unwrap()
            .unwrap()
            .failure_reason
            .as_deref(),
        Some("verified_requeue")
    );
    assert_eq!(
        f.db.get_ci_remediation(&attempt.id)
            .unwrap()
            .unwrap()
            .head_sha_after
            .as_deref(),
        Some(FIXED)
    );
    f.finish_pushing(&execution, &revision, FIXED);
    let conflict =
        f.db.insert_conflict_resolution(
            ConflictResolutionInsertInput::builder()
                .product_id(&f.candidate.product_id)
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .head_sha_before(FIXED)
                .build(),
        )
        .unwrap()
        .unwrap();
    f.db.mark_conflict_resolution_succeeded(&conflict.id, Some(RESOLVED))
        .unwrap();
    f.probe(RESOLVED, "success");
    f.settle().await;
    assert_eq!(f.github.merges(), [RESOLVED]);
}

/// What actually ended the request on mono#3949: the automatic review of
/// the conflict resolution asked for changes. That ends the request, and
/// the card must still say so after the CI fix that follows.
#[tokio::test]
async fn review_findings_on_a_fix_end_the_request_and_the_card_keeps_saying_why() {
    let log = TraceLog::default();
    let _guard = log.install();
    let f = fixture(APPROVED);
    let requested = f.request_accepted(APPROVED);
    f.attempt_ended();
    let conflict_revision = f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}attempt"));
    f.deliver(&conflict_revision);
    assert!(f.standing().is_some(), "a conflict fix keeps the request");

    let findings = f.revision("pr_review:prp_1");
    let ended = f.on_card().unwrap();
    assert_eq!(ended.id, requested.id);
    assert_eq!(ended.status, MERGE_INTENT_INVALIDATED);
    assert_eq!(
        ended.reason.as_deref(),
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
    );
    let sentence = ended.detail.clone().unwrap();
    assert!(
        sentence.contains("the automatic review asked for changes"),
        "{sentence}"
    );
    assert!(sentence.ends_with("then merge again."), "{sentence}");
    f.deliver(&findings);

    // A CI-fix revision and the head move it causes must not take the ended request's sentence off the card.
    let ci_revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}attempt"));
    f.deliver(&ci_revision);
    f.probe(FIXED, "success");
    f.settle().await;

    assert!(f.github.merges().is_empty(), "an ended request is never merged");
    let shown = f.on_card().expect("the card still explains the ended request");
    assert_eq!(shown.id, requested.id);
    assert_eq!(shown.detail.as_deref(), Some(sentence.as_str()));
    assert_eq!(f.task().review_section, Some(ReviewSection::Ready));
    // The merge poller logs endings at the start of each pass.
    assert_eq!(f.db.trace_ended_merge_intents().unwrap(), 1);
    assert!(
        log.has(&[
            "merge intent: request ended",
            "non_remediation_revision",
            "the automatic review asked for changes",
        ]),
        "an ending a trigger made is logged with its reason"
    );
}

#[tokio::test]
async fn skipped_ai_review_defers_to_the_semantic_review_decision() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    let requested = f.request_accepted(APPROVED);
    f.attempt_ended();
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
    // The review-cycle cap stopped the review: the fixed head was never judged.
    f.skip_review(FIXED, REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP);
    assert_eq!(f.task().review_section, None);
    assert_eq!(f.task().merge_queue_state.as_deref(), Some("merge_requested"));
    let review = VerdictReview {
        repaired: FIXED,
        verdict: boss_engine_merge_intent_review::Decision::NeedsReview("src/feature.rs: changes enrollment".into()),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
    assert_eq!(review.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(f.github.merges().is_empty());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.id, requested.id);
    assert_eq!(shown.status, MERGE_INTENT_ACTIVE);
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    assert_eq!(shown.decided_head_sha.as_deref(), Some(FIXED));
    assert_eq!(
        shown.detail.as_deref(),
        Some("Review before merging: src/feature.rs: changes enrollment")
    );
    assert_eq!(f.open_decision_chores().len(), 1);
    let (class, detail): (Option<String>, String) =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT error_class, detail FROM merge_intent_review_attempts WHERE intent_id = ?1",
                [&requested.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
    assert_eq!(class.as_deref(), Some("awaiting_decision"));
    assert_eq!(detail, "src/feature.rs: changes enrollment");
    settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
    assert_eq!(review.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_merge_github_refuses_ends_the_request_with_githubs_answer() {
    let log = TraceLog::default();
    let _guard = log.install();
    let f = fixture(APPROVED);
    let requested = f.request_accepted(APPROVED);
    f.attempt_ended();
    let repair = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&repair, Some(APPROVED))
        .unwrap();
    *f.github.refuse_with.lock().unwrap() =
        Some("gh pr merge failed: Pull request is not mergeable\nmore output".to_owned());
    f.settle().await;

    assert_eq!(f.github.merges(), [APPROVED]);
    assert!(f.standing().is_none());
    assert!(f.submitted_head().is_none(), "nothing is recorded for a refused merge");
    let shown = f.on_card().unwrap();
    assert_eq!(shown.id, requested.id);
    assert_eq!(shown.status, MERGE_INTENT_LAPSED);
    assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_REMERGE_REFUSED));
    assert_eq!(
        shown.detail.as_deref(),
        Some(
            "Merge again when ready: GitHub refused the automatic merge at aaaaaaa (gh pr merge failed: Pull request is not mergeable)."
        )
    );
    assert!(log.has(&["merge intent: request ended", "remerge_refused"]));
    // The refusal is the answer: it is not retried on the next probe.
    f.settle().await;
    assert_eq!(f.github.merges().len(), 1);
}

fn conflict_attempt(f: &Fixture, before: &str, base: &str) -> String {
    f.db.insert_conflict_resolution(
        ConflictResolutionInsertInput::builder()
            .product_id(&f.candidate.product_id)
            .work_item_id(&f.candidate.work_item_id)
            .pr_url(PR)
            .pr_number(42)
            .head_branch("feature")
            .base_branch("main")
            .base_sha_at_trigger(base)
            .head_sha_before(before)
            .build(),
    )
    .unwrap()
    .unwrap()
    .id
}

fn ci_attempt(f: &Fixture, before: &str) -> String {
    f.db.insert_ci_remediation(
        CiRemediationInsertInput::builder()
            .product_id(&f.candidate.product_id)
            .work_item_id(&f.candidate.work_item_id)
            .pr_url(PR)
            .pr_number(42)
            .head_branch("feature")
            .head_sha_at_trigger(before)
            .attempt_kind("fix")
            .consumes_budget(1)
            .failed_checks("[]")
            .failure_kind("pr_branch_ci")
            .build(),
    )
    .unwrap()
    .unwrap()
    .id
}

const OUTSIDE: &str = "ddddddd4444444444444444444444444444444dd";

#[tokio::test]
async fn a_failed_attempt_does_not_account_for_an_outside_push() {
    let f = fixture(APPROVED);
    let requested = f.request_accepted(APPROVED);
    f.attempt_ended();
    let attempt = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_failed(&attempt, "worker_gave_up")
        .unwrap();
    f.db.clear_chore_blocked_merge_conflict(&f.candidate.work_item_id, PR)
        .unwrap();
    // Someone outside the engine pushes; the review of that head is clean.
    f.probe(OUTSIDE, "success");
    f.settle().await;

    assert!(f.github.merges().is_empty(), "the approval was for different content");
    let shown = f.on_card().unwrap();
    assert_eq!(shown.id, requested.id);
    assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
}

#[tokio::test]
async fn a_repair_receipt_does_not_authorize_an_unrelated_push() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let attempt = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&attempt, Some(FIXED)).unwrap();
    f.probe(OUTSIDE, "success");
    f.settle().await;

    assert!(f.github.merges().is_empty());
    let shown = f.on_card().unwrap();
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_CHANGED_OUTSIDE_REMEDIATION)
    );
    assert!(
        shown
            .detail
            .unwrap()
            .contains("beyond what the automatic fixes account for")
    );
}

#[tokio::test]
async fn semantic_review_judges_the_whole_patch_after_cycle_cap_and_noop_skips() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.attempt_ended();
    // A substantive conflict fix whose review stopped at the cycle cap.
    let conflict = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&conflict, Some(FIXED)).unwrap();
    f.observe(FIXED, "fail");
    f.skip_review(FIXED, REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP);
    // CI is red; a pure-rebase CI fix moves the head again and is skipped as a no-op.
    let ci = ci_attempt(&f, FIXED);
    f.db.mark_ci_remediation_succeeded(&ci, Some(RESOLVED)).unwrap();
    f.observe(RESOLVED, "success");
    f.skip_review(RESOLVED, REVIEW_GATE_OUTCOME_SKIPPED_NOOP);
    let review = VerdictReview {
        repaired: RESOLVED,
        verdict: boss_engine_merge_intent_review::Decision::Equivalent("Same approved behavior".into()),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
    assert_eq!(review.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(f.github.merges(), [RESOLVED]);
    assert!(f.standing().is_some());
}

#[tokio::test]
async fn a_no_op_skip_after_a_cleared_fix_is_merged_again() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let conflict = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&conflict, Some(FIXED)).unwrap();
    f.observe(FIXED, "fail");
    f.mark_head_reviewed_clean(FIXED);
    let ci = ci_attempt(&f, FIXED);
    f.db.mark_ci_remediation_succeeded(&ci, Some(RESOLVED)).unwrap();
    f.observe(RESOLVED, "success");
    f.skip_review(RESOLVED, REVIEW_GATE_OUTCOME_SKIPPED_NOOP);
    f.settle().await;
    assert_eq!(f.github.merges(), [RESOLVED]);
}

#[path = "merge_intent_retry_tests.rs"]
mod retry_tests;

#[tokio::test]
async fn a_request_already_merged_again_three_times_returns_to_review() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let repair = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&repair, Some(APPROVED))
        .unwrap();
    f.db.connect()
        .unwrap()
        .execute("UPDATE merge_intents SET automatic_merges = ?1", [MAX_AUTOMATIC_MERGES])
        .unwrap();
    f.settle().await;
    assert!(f.github.merges().is_empty());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_NEEDS_REVIEW);
    assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_REMERGE_LIMIT));
}

#[tokio::test]
async fn a_trunk_product_is_never_merged_through_github() {
    let f = fixture(APPROVED);
    f.db.set_product_merge_mechanism(&f.candidate.product_id, Some("trunk_queue"))
        .unwrap();
    f.db.record_merge_intent(&f.candidate.work_item_id, PR, Some(APPROVED))
        .unwrap();
    f.settle().await;
    assert!(f.github.merges().is_empty());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_LAPSED);
    assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_ATTEMPT_ENDED));
}

#[tokio::test]
async fn equivalent_trunk_conflict_repair_resumes_parked_submission_or_lapses_without_one() {
    for parked in [false, true] {
        let f = fixture(APPROVED);
        f.db.set_product_merge_mechanism(&f.candidate.product_id, Some("trunk_queue"))
            .unwrap();
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let repair = conflict_attempt(&f, APPROVED, "base");
        f.db.mark_conflict_resolution_succeeded(&repair, Some(FIXED)).unwrap();
        if parked {
            f.db.insert_trunk_merge_intent(
                crate::work::TrunkMergeIntentInsertInput::builder()
                    .work_item_id(&f.candidate.work_item_id)
                    .pr_url(PR)
                    .pr_number(42)
                    .repo("example/repo")
                    .target_branch("main")
                    .initial_trunk_state(crate::work::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
                    .build(),
            )
            .unwrap()
            .expect("parked submission");
        }
        f.probe(FIXED, "success");
        assert!(
            settle(&f.db, &f.candidate, &f.github, &EquivalentReview)
                .await
                .unwrap()
                .is_some()
        );
        for _ in 0..2 {
            let shown = f.on_card().unwrap();
            assert_eq!(shown.decided_head_sha.as_deref(), Some(FIXED));
            if parked {
                assert_eq!(shown.status, MERGE_INTENT_ACTIVE);
                let trunk =
                    f.db.get_active_trunk_merge_intent(&f.candidate.work_item_id)
                        .unwrap()
                        .unwrap();
                assert_eq!(
                    trunk.last_trunk_state.as_deref(),
                    Some(crate::work::TRUNK_INTENT_AWAITING_RESUBMIT)
                );
            } else {
                assert_eq!(shown.status, MERGE_INTENT_LAPSED);
                assert!(shown.detail.unwrap().contains("Merge again to retry"));
                assert!(f.standing().is_none());
            }
            assert!(
                settle(&f.db, &f.candidate, &f.github, &EquivalentReview)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(f.github.merges().is_empty());
        }
    }
}

#[tokio::test]
async fn a_conflict_fix_that_changes_authored_lines_needs_review_naming_files() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let repair = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&repair, Some(FIXED)).unwrap();
    f.probe(FIXED, "success");
    let review = VerdictReview {
        repaired: FIXED,
        verdict: boss_engine_merge_intent_review::Decision::NeedsReview(
            "Enrolls every driver instead of only the approved drivers. (src/feature.rs)".into(),
        ),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
    assert!(f.github.merges().is_empty());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_ACTIVE);
    assert_eq!(
        shown.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    let detail = shown.detail.unwrap();
    assert!(detail.contains("src/feature.rs"), "{detail}");
    assert!(detail.contains("Enrolls every driver"), "{detail}");
    assert_eq!(f.open_decision_chores().len(), 1);
}

/// A request withdrawn while GitHub is being called must not leave a
/// merge armed that nobody is asking for.
#[tokio::test]
async fn a_request_that_ends_while_github_is_called_has_its_merge_turned_off() {
    let f = fixture(APPROVED);
    let id = f.candidate.work_item_id.clone();
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let repair = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&repair, Some(APPROVED))
        .unwrap();
    let db = f.db.clone();
    let parked = id.clone();
    *f.github.during_merge.lock().unwrap() = Some(Box::new(move || {
        db.park_work_item_as_actor(&parked, true, Some("not now"), "human")
            .unwrap();
    }));
    f.settle().await;

    assert_eq!(f.github.merges(), [APPROVED], "GitHub had already accepted it");
    assert!(f.standing().is_none(), "parking ended the request");
    assert!(f.submitted_head().is_none(), "the merge is not recorded as wanted");
    assert!(
        f.db.list_pending_merge_disarms()
            .unwrap()
            .iter()
            .any(|pending| pending.work_item_id == id),
        "the poller is left to turn the unwanted merge off"
    );
    assert_eq!(f.on_card().unwrap().reason.as_deref(), Some("parked"));
}

#[tokio::test]
async fn an_unchanged_head_without_submission_or_repair_ends_visibly() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.attempt_ended();
    f.settle().await;
    assert!(f.standing().is_none());
    assert!(f.github.merges().is_empty());
    let shown = f.on_card().unwrap();
    assert_eq!(shown.status, MERGE_INTENT_LAPSED);
    assert_eq!(shown.reason.as_deref(), Some(MERGE_INTENT_REASON_ATTEMPT_ENDED));
    assert!(shown.detail.unwrap().contains("Merge again to retry"));
}

struct FailingReview(std::sync::atomic::AtomicUsize);
#[async_trait]
impl boss_engine_merge_intent_review::RepairReview for FailingReview {
    async fn assess(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<boss_engine_merge_intent_review::Decision, boss_engine_merge_intent_review::TransientFailure> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(boss_engine_merge_intent_review::TransientFailure(
            "failed to fetch the approved head".into(),
        ))
    }
}

#[tokio::test]
async fn repair_review_failure_backs_off_and_ends_after_three_attempts() {
    let f = fixture(APPROVED);
    f.request_accepted(APPROVED);
    f.attempt_ended();
    let repair = conflict_attempt(&f, APPROVED, "base");
    f.db.mark_conflict_resolution_succeeded(&repair, Some(FIXED)).unwrap();
    f.probe(FIXED, "success");
    let review = FailingReview(std::sync::atomic::AtomicUsize::new(0));
    for attempt in 1..=3 {
        settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
        settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
        assert_eq!(review.0.load(std::sync::atomic::Ordering::SeqCst), attempt);
        if attempt < 3 {
            assert!(
                f.standing()
                    .unwrap()
                    .detail
                    .unwrap()
                    .contains("temporarily unavailable")
            );
            f.db.connect()
                .unwrap()
                .execute(
                    "UPDATE merge_intent_review_attempts SET last_attempt = last_attempt - 300",
                    [],
                )
                .unwrap();
        }
    }
    assert!(f.github.merges().is_empty());
    let held = f
        .standing()
        .expect("intent stays held awaiting owner decision instead of ending silently");
    assert_eq!(
        held.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    let detail = held.detail.unwrap();
    assert!(detail.contains("failed three times"));
    assert!(detail.contains("failed to fetch the approved head"));
    assert_eq!(f.open_decision_chores().len(), 1);
    assert!(settle(&f.db, &f.candidate, &f.github, &review).await.unwrap().is_none());
    assert!(f.github.merges().is_empty());
    assert_eq!(review.0.load(std::sync::atomic::Ordering::SeqCst), 3);
    let row: (i64, String) =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT attempts, error_class FROM merge_intent_review_attempts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
    assert_eq!(row, (3, "awaiting_decision".into()));
}

#[tokio::test]
async fn ci_revision_link_disarms_auto_merge_before_the_repair_can_publish() {
    let f = fixture(APPROVED);
    let requested = f.request_accepted(APPROVED);
    let attempt = ci_attempt(&f, APPROVED);
    let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{attempt}"));
    f.db.set_ci_remediation_revision_task_id(&attempt, &revision.id)
        .unwrap();
    assert!(
        f.db.get_active_github_merge_intent(&f.candidate.work_item_id, PR)
            .unwrap()
            .is_none()
    );
    assert!(f.db.merge_disarm_pending(&f.candidate.work_item_id, PR).unwrap());
    assert_eq!(f.standing().unwrap().id, requested.id);
    f.settle().await;
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn withdrawn_queue_repair_delivers_changed_or_unchanged_head_without_requeue() {
    for head in [APPROVED, FIXED] {
        let f = fixture(APPROVED);
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let attempt =
            f.db.insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&f.candidate.product_id)
                    .work_item_id(&f.candidate.work_item_id)
                    .pr_url(PR)
                    .pr_number(42)
                    .head_branch("feature")
                    .head_sha_at_trigger(format!("mq:{APPROVED}"))
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks(r#"[{"name":"bazel-build-test","target_url":"https://buildkite.com/example/1"}]"#)
                    .failure_kind("merge_queue_rebounce")
                    .before_commit_sha(RESOLVED)
                    .build(),
            )
            .unwrap()
            .unwrap();
        let revision = f.revision(&format!("{CREATED_VIA_CI_FIX_PREFIX}{}", attempt.id));
        f.db.set_ci_remediation_revision_task_id(&attempt.id, &revision.id)
            .unwrap();
        let execution = f.start_running(&revision);
        f.db.update_work_item(
            &f.candidate.work_item_id,
            WorkItemPatch {
                status: Some("todo".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(f.on_card().is_none(), "withdrawal removes the card projection");
        assert!(f.db.merge_intent_ended(&f.candidate.work_item_id, PR).unwrap());
        let payload = RunDoneProposalPayload {
            outcome: RunDoneOutcome::Delivered,
            summary: "Verified repair; engine owns merge authorization".into(),
            question: None,
            superseded_by: None,
            queue_ci_evidence: Some(
                QueueCiEvidence::builder()
                    .main_sha(OUTSIDE)
                    .verified_head_sha(head)
                    .queue_sha(RESOLVED)
                    .queue_base_sha(OUTSIDE)
                    .runs(vec![QueueCiRun {
                        check_name: "bazel-build-test".into(),
                        source_url: "https://buildkite.com/example/1".into(),
                        command: "bazel test //tools/boss/engine/core:engine_lib_test".into(),
                        exit_code: 0,
                        output: "passed".into(),
                        coverage: "whole job".into(),
                    }])
                    .build(),
            ),
        };
        let applied =
            f.db.submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &revision.id,
                kind: ProposalKind::RunDone,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: "cancelled-repair",
            })
            .unwrap()
            .unwrap()
            .proposal;
        assert_eq!(applied.state, ProposalState::Applied, "{:?}", applied.decision_reason);
        f.finish_pushing(&execution, &revision, head);
        f.db.update_work_item(
            &f.candidate.work_item_id,
            WorkItemPatch {
                status: Some("in_review".into()),
                ..Default::default()
            },
        )
        .unwrap();
        f.probe(head, "success");
        f.settle().await;
        assert!(f.standing().is_none());
        assert!(f.submitted_head().is_none());
        assert!(f.github.merges().is_empty(), "cancelled head {head} was submitted");
    }
}

struct VerdictReview {
    repaired: &'static str,
    verdict: boss_engine_merge_intent_review::Decision,
    calls: std::sync::atomic::AtomicUsize,
}
#[async_trait]
impl boss_engine_merge_intent_review::RepairReview for VerdictReview {
    async fn assess(
        &self,
        _: &str,
        approved: &str,
        repaired: &str,
    ) -> Result<boss_engine_merge_intent_review::Decision, boss_engine_merge_intent_review::TransientFailure> {
        assert_eq!((approved, repaired), (APPROVED, self.repaired));
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(self.verdict.clone())
    }
}

#[tokio::test]
async fn semantic_review_ends_definitive_failures_and_remembers_exact_head_approval() {
    use boss_engine_merge_intent_review::Decision;
    for verdict in [
        Decision::Equivalent("Same behavior".into()),
        Decision::NeedsReview("src/feature.rs changes enrollment".into()),
        Decision::NeedsReview("No repair review API key is configured".into()),
        Decision::StructuredNeedsReview(boss_protocol::MergeRepairReview {
            primary_concern: None,
            summary: "The conflict fix changes enrollment and needs review.".into(),
            items: vec![boss_protocol::MergeRepairReviewItem {
                file: "src/feature.rs".into(),
                description: "Enrolls every driver".into(),
            }],
            detail: "The conflict fix enrolls drivers excluded before the fix.".into(),
        }),
    ] {
        let f = fixture(APPROVED);
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let repair = conflict_attempt(&f, APPROVED, "base");
        f.db.mark_conflict_resolution_succeeded(&repair, Some(FIXED)).unwrap();
        f.probe(FIXED, "success");
        let review = VerdictReview {
            repaired: FIXED,
            verdict: verdict.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
        match verdict {
            Decision::Equivalent(_) => {
                assert_eq!(f.github.merges(), [FIXED]);
                for count in 2..=MAX_AUTOMATIC_MERGES {
                    f.attempt_ended();
                    settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
                    assert_eq!(f.github.merges(), vec![FIXED; count as usize]);
                    assert_eq!(f.standing().unwrap().automatic_merges, count);
                }
                f.attempt_ended();
                settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
                assert_eq!(f.github.merges(), vec![FIXED; MAX_AUTOMATIC_MERGES as usize]);
                assert_eq!(
                    f.on_card().unwrap().reason.as_deref(),
                    Some(MERGE_INTENT_REASON_REMERGE_LIMIT)
                );
            }
            Decision::StructuredNeedsReview(finding) => {
                assert!(f.github.merges().is_empty());
                let held = f
                    .standing()
                    .expect("structured repair review hold must keep the intent and ask the owner");
                assert_eq!(
                    held.reason.as_deref(),
                    Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
                );
                assert_eq!(
                    held.detail.as_deref(),
                    Some(format!("Review before merging: {}", finding.summary).as_str())
                );
                assert_eq!(
                    f.open_decision_chores().len(),
                    1,
                    "a plain-language owner decision chore must be raised for structured review"
                );
                let (error_class, stored): (Option<String>, String) =
                    f.db.connect()
                        .unwrap()
                        .query_row(
                            "SELECT error_class, detail FROM merge_intent_review_attempts WHERE intent_id = ?1 AND head_sha = ?2",
                            rusqlite::params![held.id, FIXED],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .unwrap();
                assert_eq!(error_class, None);
                assert_eq!(
                    serde_json::from_str::<boss_protocol::MergeRepairReview>(&stored).unwrap(),
                    finding
                );
                // Re-running settle on the same head is idempotent (no duplicate model call or chore).
                settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
                assert_eq!(f.open_decision_chores().len(), 1);
            }
            Decision::NeedsOwnerJudgement(escalation) => {
                assert!(f.github.merges().is_empty());
                let held = f
                    .standing()
                    .expect("owner judgement hold must keep the intent and ask the owner");
                assert_eq!(
                    held.reason.as_deref(),
                    Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
                );
                assert!(held.detail.unwrap().contains(&escalation.summary));
                assert_eq!(f.open_decision_chores().len(), 1);
            }
            Decision::NeedsReview(detail) => {
                assert!(f.github.merges().is_empty());
                let held = f
                    .standing()
                    .expect("repair review hold must keep the intent and ask the owner");
                assert_eq!(
                    held.reason.as_deref(),
                    Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
                );
                assert!(held.detail.unwrap().contains(&detail));
                assert_eq!(
                    f.open_decision_chores().len(),
                    1,
                    "a plain-language owner decision chore must be raised"
                );
                // Re-running settle on the same head is idempotent (no duplicate model call or chore).
                settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
                assert_eq!(f.open_decision_chores().len(), 1);
            }
        }
        assert_eq!(review.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn definitive_repair_review_rolls_back_if_holding_the_request_fails() {
    let f = fixture(APPROVED);
    let request = f.request_accepted(APPROVED);
    f.db.claim_merge_repair_review(&request.id, FIXED).unwrap();
    f.db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_review_hold BEFORE UPDATE ON merge_intents
         WHEN NEW.reason = 'awaiting_owner_decision' BEGIN SELECT RAISE(ABORT, 'hold failed'); END;",
        )
        .unwrap();
    let err =
        f.db.hold_merge_intent_after_review(&request.id, FIXED, "src/feature.rs: behavior changed")
            .unwrap_err();
    assert!(err.to_string().contains("hold failed"));
    assert_eq!(f.standing().unwrap().detail, request.detail);
    assert!(f.open_decision_chores().is_empty());
    let detail: Option<String> =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT detail FROM merge_intent_review_attempts WHERE intent_id = ?1",
                [&request.id],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(detail, None, "the review decision must roll back with the failed hold");
}

#[tokio::test]
async fn repair_review_hold_raises_owner_decision_and_clears_or_continues_across_later_heads_and_answers() {
    use boss_engine_merge_intent_review::Decision;

    struct PerHeadReview {
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait]
    impl boss_engine_merge_intent_review::RepairReview for PerHeadReview {
        async fn assess(
            &self,
            _: &str,
            approved: &str,
            repaired: &str,
        ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
            assert_eq!(approved, APPROVED);
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if repaired == FIXED {
                Ok(Decision::NeedsReview("removed two assertions from test suite".into()))
            } else {
                Ok(Decision::Equivalent("restored test suite assertions".into()))
            }
        }
    }

    // 1. Sequence A (mono#4027 head progression): repair 1 (`FIXED`) weakens tests ->
    //    raises owner decision chore & shows `merge_blocked` on `FIXED` (never `no_decision`);
    //    later repair 2 (`RESOLVED`) restores tests -> retires stale `FIXED` decision chore,
    //    clears `merge_blocked`, re-evaluates `APPROVED -> RESOLVED`, and merges automatically!
    {
        let f = fixture(APPROVED);
        let requested = f.request_accepted(APPROVED);
        f.attempt_ended();
        let repair_1 = conflict_attempt(&f, APPROVED, "main");
        f.db.mark_conflict_resolution_succeeded(&repair_1, Some(FIXED)).unwrap();
        f.probe(FIXED, "success");

        let review = PerHeadReview {
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
        assert!(f.github.merges().is_empty());

        let held = f.standing().expect("intent kept standing while awaiting owner call");
        assert_eq!(held.id, requested.id);
        assert_eq!(
            held.reason.as_deref(),
            Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
        );
        assert_eq!(
            f.task().merge_blocking_state.as_ref().map(|b| b.kind.as_str()),
            Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED)
        );
        let chores = f.open_decision_chores();
        assert_eq!(chores.len(), 1);
        assert_eq!(f.task().status, crate::work::TaskStatus::InReview);

        // Repair 2 pushes `RESOLVED` (restoring the tests).
        let repair_2 = ci_attempt(&f, FIXED);
        f.db.mark_ci_remediation_succeeded(&repair_2, Some(RESOLVED)).unwrap();
        f.probe(RESOLVED, "success");

        assert!(
            f.open_decision_chores().is_empty(),
            "moving to a newer head must automatically withdraw the stale head's decision chore"
        );
        assert_eq!(
            f.task().merge_blocking_state,
            None,
            "the older head's review-before-merging block must not survive onto RESOLVED"
        );

        settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
        assert_eq!(review.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            f.github.merges(),
            [RESOLVED],
            "re-evaluating APPROVED -> RESOLVED must merge once equivalence is restored"
        );
    }

    // 2. Sequence B: owner answers "Merge this pull request" on the held head ->
    //    merges `FIXED` on the next settle without calling RepairReview again.
    {
        let f = fixture(APPROVED);
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let repair = conflict_attempt(&f, APPROVED, "main");
        f.db.mark_conflict_resolution_succeeded(&repair, Some(FIXED)).unwrap();
        f.probe(FIXED, "success");
        let review = PerHeadReview {
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
        let decision = &f.open_decision_chores()[0];
        let outcome =
            f.db.answer_operator_question(
                &decision.id,
                OperatorAnswer::MultipleChoice {
                    value: crate::work::merge_intent_decision::CHOICE_MERGE_PR.to_owned(),
                },
            )
            .unwrap();
        assert!(outcome.touched_work_item_ids.contains(&f.candidate.work_item_id));
        assert!(f.open_decision_chores().is_empty());

        settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
        assert_eq!(review.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(f.github.merges(), [FIXED]);
    }

    // 3. Sequence C: owner answers "Leave in review without merging" ->
    //    ends with `owner_declined` (never `no_decision`), and a later head move
    //    clears `merge_blocked`.
    {
        let f = fixture(APPROVED);
        f.request_accepted(APPROVED);
        f.attempt_ended();
        let repair = conflict_attempt(&f, APPROVED, "main");
        f.db.mark_conflict_resolution_succeeded(&repair, Some(FIXED)).unwrap();
        f.probe(FIXED, "success");
        let review = PerHeadReview {
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        settle(&f.db, &f.candidate, &f.github, &review).await.unwrap();
        let decision = &f.open_decision_chores()[0];
        f.db.answer_operator_question(
            &decision.id,
            OperatorAnswer::MultipleChoice {
                value: crate::work::merge_intent_decision::CHOICE_LEAVE_IN_REVIEW.to_owned(),
            },
        )
        .unwrap();
        assert!(f.standing().is_none());
        let archived_by: Option<String> =
            f.db.connect()
                .unwrap()
                .query_row("SELECT archived_by FROM tasks WHERE id = ?1", [&decision.id], |row| {
                    row.get(0)
                })
                .unwrap();
        assert_ne!(
            archived_by.as_deref(),
            Some("merge_intent_decision_retired"),
            "declined decision chore must keep operator-answer archive attribution, not engine retirement"
        );
        let ended = f.on_card().unwrap();
        assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(ended.reason.as_deref(), Some(MERGE_INTENT_REASON_OWNER_DECLINED));
        assert_eq!(
            f.task().merge_blocking_state.as_ref().map(|b| b.kind.as_str()),
            Some(MERGE_BLOCKING_KIND_MERGE_BLOCKED)
        );

        // Advancing to RESOLVED clears `merge_blocked` on the new head.
        f.probe(RESOLVED, "success");
        assert_eq!(f.task().merge_blocking_state, None);
    }
}

#[tokio::test]
async fn retired_conflict_revision_leaves_resolving_conflicts_while_settlement_waits_for_gates() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    f.request_accepted(APPROVED);
    f.attempt_ended();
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
    let revision = f.revision(&format!("{CREATED_VIA_MERGE_CONFLICT_PREFIX}{}", attempt.id));
    f.db.set_conflict_resolution_revision_task_id(&attempt.id, &revision.id)
        .unwrap();
    f.deliver_pushing(&revision, FIXED);
    f.probe(FIXED, "success");
    f.db.clear_resolved_pr_signal(id, PR, false).unwrap();
    assert_eq!(
        f.db.get_conflict_resolution(&attempt.id).unwrap().unwrap().status,
        "succeeded"
    );
    assert_eq!(f.task().merge_queue_state.as_deref(), Some("merge_requested"));
    assert_eq!(f.task().merge_blocking_state, None);
    assert!(f.task().merge_intent.as_ref().is_some_and(|i| i.is_active()));
    let (WorkItem::Task(ready) | WorkItem::Chore(ready)) = f.db.get_work_item_for_merge_readiness(id).unwrap() else {
        panic!("expected task")
    };
    assert_eq!(ready.review_section, Some(ReviewSection::Ready));
    // CI still gates re-arming while the standing request waits in Merging.
    f.probe(FIXED, "in_progress");
    f.settle().await;
    assert!(f.github.merges().is_empty());
    assert_eq!(f.task().merge_queue_state.as_deref(), Some("merge_requested"));
    assert_eq!(f.task().review_section, None);
    assert_eq!(
        f.task().merge_popover_status.unwrap().summary,
        "Merge: waiting for checks"
    );
    f.probe(FIXED, "success");
    f.settle().await;
    assert_eq!(f.github.merges(), [FIXED]);
}

/// A claimed parked Trunk request whose settlement task died (e.g.
/// engine restart) is recovered on the next clean probe after DB reopen:
/// the parked Trunk intent advances to `awaiting_resubmit`, the card shows
/// `queued`, and the claim is lifted without another Merge press.
#[tokio::test]
async fn claimed_parked_trunk_request_recovers_after_db_reopen_on_clean_probe() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let db = WorkDb::open(db_path.clone()).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Parked claim recovery");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Recoverable");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..Default::default()
        },
    )
    .unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.id.clone(),
        product_id: product.id,
        pr_url: PR.into(),
    };
    let claimed = db.record_claimed_merge_intent(&task.id, PR).unwrap();
    assert_eq!(
        claimed.reason.as_deref(),
        Some(crate::work::MERGE_INTENT_CLAIMED_REASON)
    );
    db.insert_trunk_merge_intent(
        crate::work::TrunkMergeIntentInsertInput::builder()
            .work_item_id(&task.id)
            .pr_url(PR)
            .pr_number(42)
            .repo("example/repo")
            .target_branch("main")
            .initial_trunk_state(crate::work::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            .build(),
    )
    .unwrap()
    .expect("parked trunk intent");
    db.update_task_pr_poll_state(
        &task.id,
        PrPollStateInput {
            caller: "merge_intent_reopen_test",
            ci_required_state: "success",
            review_required_state: "approved",
            pr_mergeable_state: "mergeable",
            pr_head_sha: Some(FIXED),
            ..Default::default()
        },
    )
    .unwrap();

    // Simulate engine restart by dropping and reopening the database.
    drop(db);
    let reopened = WorkDb::open(db_path).unwrap();

    settle_after_clean_probe(
        &reopened,
        &NoopExecutionPublisher,
        &candidate,
        &FakeGitHub::default(),
        &EquivalentReview,
    )
    .await;

    let trunk = reopened
        .get_active_trunk_merge_intent(&task.id)
        .unwrap()
        .expect("trunk intent stays active for resubmit");
    assert_eq!(
        trunk.last_trunk_state.as_deref(),
        Some(boss_engine_merge_poller::trunk_merge::TRUNK_INTENT_AWAITING_RESUBMIT),
        "reconciliation must advance the parked Trunk intent to awaiting_resubmit",
    );
    let standing = reopened
        .active_merge_intent(&task.id, PR)
        .unwrap()
        .expect("standing merge request remains active");
    assert_eq!(standing.reason, None, "claim must be lifted after recovery");
    let WorkItem::Chore(task) = reopened.get_work_item(&task.id).unwrap() else {
        panic!("chore");
    };
    assert_eq!(task.merge_queue_state.as_deref(), Some("queued"));
}

#[test]
fn recovery_cannot_enter_between_claim_commit_and_live_registration() {
    let f = fixture(APPROVED);
    let id = &f.candidate.work_item_id;
    park_trunk_intent_for_conflict(&f);
    std::thread::scope(|scope| {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let (_claim, guard) = record_parked_request_claim_with(&f.db, id, PR, || {
            assert!(
                IN_FLIGHT_PARKED_CLAIMS.try_lock().is_err(),
                "recovery must be excluded even after the durable commit"
            );
            assert_eq!(
                f.db.active_merge_intent(id, PR).unwrap().unwrap().reason.as_deref(),
                Some(crate::work::MERGE_INTENT_CLAIMED_REASON)
            );
            let f = &f;
            scope.spawn(move || {
                entered_tx.send(()).unwrap();
                result_tx
                    .send(
                        tokio::runtime::Runtime::new()
                            .unwrap()
                            .block_on(settle(&f.db, &f.candidate, &f.github, &EquivalentReview))
                            .unwrap()
                            .is_none(),
                    )
                    .unwrap();
            });
            entered_rx.recv().unwrap();
            assert!(matches!(
                result_rx.recv_timeout(std::time::Duration::from_millis(50)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
        })
        .unwrap();
        assert!(result_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap());
        assert!(
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(settle(&f.db, &f.candidate, &f.github, &EquivalentReview))
                .unwrap()
                .is_none()
        );
        drop(guard);
    });
}
