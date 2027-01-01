use boss_work_db::WorkDbTestCreators;
use std::sync::Mutex;

use super::*;
use boss_engine_merge_intent_review::{Decision, RepairReview, ReviewFixContext, TransientFailure};
use boss_protocol::{
    CREATED_VIA_PR_REVIEW_PREFIX, CreateExecutionInput, CreateRevisionInput, ExecutionKind, MERGE_INTENT_ACTIVE,
    MERGE_INTENT_CONTINUED_REVIEW_FIX_PREFIX, MERGE_INTENT_INVALIDATED, MERGE_INTENT_NEEDS_REVIEW,
    MERGE_INTENT_REASON_AWAITING_OWNER_DECISION, MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
    MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX, MERGE_INTENT_WITHDRAWN, MergeRepairReview, MergeRepairReviewItem,
    TaskStatus, WorkItemPatch,
};
use boss_work_db::{FakePrStateChecker, GithubMergeIntentInsertInput, PrOpenState};

const PR: &str = "https://github.com/spinyfin/mono/pull/4330";
const APPROVED: &str = "1111111111111111111111111111111111111111";
const FIXED_1: &str = "2222222222222222222222222222222222222222";
const FIXED_2: &str = "3333333333333333333333333333333333333333";

struct RecordingMergeExecutor {
    merges: Mutex<Vec<Option<String>>>,
}

impl RecordingMergeExecutor {
    fn new() -> Self {
        Self {
            merges: Mutex::new(Vec::new()),
        }
    }

    fn merges(&self) -> Vec<Option<String>> {
        self.merges.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl DirectMergeExecutor for RecordingMergeExecutor {
    async fn execute(&self, _pr_url: &str) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
        self.execute_matching_head(_pr_url, None).await
    }

    async fn execute_matching_head(
        &self,
        _pr_url: &str,
        expected_head_sha: Option<&str>,
    ) -> anyhow::Result<crate::merge_when_ready::DirectMergeSuccess> {
        self.merges.lock().unwrap().push(expected_head_sha.map(str::to_owned));
        Ok(crate::merge_when_ready::DirectMergeSuccess {
            head_sha: expected_head_sha.unwrap_or(APPROVED).to_owned(),
        })
    }

    async fn disarm(&self, _pr_url: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn auto_merge_enabled(&self, _pr_url: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
}

struct RecordingReviewFixReviewer {
    outcome: Mutex<Option<Result<Decision, TransientFailure>>>,
    seen: Mutex<Vec<(String, String, ReviewFixContext)>>,
}

impl RecordingReviewFixReviewer {
    fn returning(result: Result<Decision, TransientFailure>) -> Self {
        Self {
            outcome: Mutex::new(Some(result)),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, String, ReviewFixContext)> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl RepairReview for RecordingReviewFixReviewer {
    async fn assess_for_ready(
        &self,
        _pr_url: &str,
        _approved: &str,
        _repaired: &str,
        _: &boss_engine_merge_intent_review::RepairReviewContext,
    ) -> Result<Decision, TransientFailure> {
        panic!("expected assess_review_fix, not conflict assess")
    }

    async fn assess_review_fix(
        &self,
        _pr_url: &str,
        approved: &str,
        repaired: &str,
        context: &ReviewFixContext,
    ) -> Result<Decision, TransientFailure> {
        self.seen
            .lock()
            .unwrap()
            .push((approved.to_owned(), repaired.to_owned(), context.clone()));
        self.outcome
            .lock()
            .unwrap()
            .as_ref()
            .expect("outcome configured")
            .clone()
    }
}

struct UnconfiguredReviewer;

#[async_trait::async_trait]
impl RepairReview for UnconfiguredReviewer {
    async fn assess_for_ready(
        &self,
        _pr_url: &str,
        _approved: &str,
        _repaired: &str,
        _: &boss_engine_merge_intent_review::RepairReviewContext,
    ) -> Result<Decision, TransientFailure> {
        panic!("unexpected conflict assess")
    }
}

struct ReviewFixScene {
    db: WorkDb,
    candidate: PendingMergeCheck,
    executor: RecordingMergeExecutor,
}

impl ReviewFixScene {
    fn new() -> Self {
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Review fix merge");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE products SET merge_mechanism = 'direct' WHERE id = ?1",
                [&product.id],
            )
            .unwrap();
        let chore = db
            .create_chore(
                boss_protocol::CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Ship PR")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..Default::default()
            },
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = ?2, pr_mergeable_state = 'mergeable',
                                  ci_required_state = 'success', last_reviewed_sha = ?2
                 WHERE id = ?1",
                rusqlite::params![chore.id, APPROVED],
            )
            .unwrap();
        let intent = db.record_merge_intent(&chore.id, PR, Some(APPROVED)).unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 10 WHERE id = ?1",
                [&intent.id],
            )
            .unwrap();
        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&chore.id)
                .pr_url(PR)
                .head_sha(APPROVED)
                .build(),
            "{}",
        )
        .unwrap();
        Self {
            db,
            candidate: PendingMergeCheck {
                work_item_id: chore.id,
                product_id: product.id,
                pr_url: PR.to_owned(),
            },
            executor: RecordingMergeExecutor::new(),
        }
    }

    fn create_review_revision(&self, id_suffix: &str, name: &str, file: &str, hold: bool) -> Task {
        let description = format!(
            "### [medium] Clarify error wording\n**File:** `{file}`  \n**Category:** readability  \n**Confidence:** high\n\nClarify wording.\n"
        );
        self.db
            .create_review_finding_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&self.candidate.work_item_id)
                    .name(name)
                    .description(description)
                    .created_via(format!("{CREATED_VIA_PR_REVIEW_PREFIX}{id_suffix}"))
                    .autostart(false)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
                hold,
            )
            .unwrap()
    }

    fn finish_revision_and_green_pr(&self, revision_id: &str, pushed_head: &str) {
        // Completing a prerequisite can already queue this revision. Finish
        // that writer instead of leaving it pending beside a synthetic completion.
        let exec = self
            .db
            .list_executions(Some(revision_id))
            .unwrap()
            .into_iter()
            .find(|execution| {
                execution.kind == ExecutionKind::RevisionImplementation && !execution.status.is_terminal()
            })
            .unwrap_or_else(|| {
                self.db
                    .create_execution(
                        CreateExecutionInput::builder()
                            .work_item_id(revision_id)
                            .kind(ExecutionKind::RevisionImplementation)
                            .repo_remote_url("https://github.com/spinyfin/mono.git")
                            .pr_url(PR)
                            .build(),
                    )
                    .unwrap()
            });
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed', finished_at = strftime('%s', 'now') WHERE id = ?1",
                [&exec.id],
            )
            .unwrap();
        self.db.record_execution_pr_head_after(&exec.id, pushed_head).unwrap();
        self.db
            .update_work_item(
                revision_id,
                WorkItemPatch {
                    status: Some("in_review".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        // Finish any pending GitHub auto-merge disarm and observe the green head.
        let _ = self.db.complete_merge_disarm(&self.candidate.work_item_id, PR);
        let conn = self.db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET pr_head_sha = ?2, pr_mergeable_state = 'mergeable',
                              ci_required_state = 'success', last_reviewed_sha = ?2
             WHERE id = ?1",
            rusqlite::params![self.candidate.work_item_id, pushed_head],
        )
        .unwrap();
    }

    fn on_card(&self) -> Option<MergeIntent> {
        let (WorkItem::Chore(task) | WorkItem::Task(task)) =
            self.db.get_work_item(&self.candidate.work_item_id).unwrap()
        else {
            panic!("expected task/chore");
        };
        task.merge_intent
    }

    fn open_decision_chores(&self) -> Vec<boss_protocol::Task> {
        self.db
            .get_work_tree(&self.candidate.product_id)
            .unwrap()
            .chores
            .into_iter()
            .filter(|c| {
                crate::work::merge_intent_decision::is_merge_intent_decision_item(c) && c.status == TaskStatus::Blocked
            })
            .collect()
    }
}

#[tokio::test]
async fn minor_review_fix_holds_disarms_and_reapplies_merge_request() {
    let scene = ReviewFixScene::new();
    let rev = scene.create_review_revision("prop_1", "PR #4330 review: 1 finding(s)", "src/a.rs", true);

    let held = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR)
        .unwrap()
        .expect("merge intent stays active while held for review fix");
    assert_eq!(held.reason.as_deref(), Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX));
    assert!(
        scene
            .db
            .merge_disarm_pending(&scene.candidate.work_item_id, PR)
            .unwrap(),
        "armed GitHub auto-merge must be disarmed while the review fix runs"
    );

    scene.finish_revision_and_green_pr(&rev.id, FIXED_1);

    let reviewer = RecordingReviewFixReviewer::returning(Ok(Decision::Equivalent(
        "Clarified the retry wording in `src/a.rs`.".into(),
    )));
    let settled = settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true)
        .await
        .unwrap();
    assert!(matches!(
        settled,
        Some(Settled::Remerged {
            ref head,
            basis: RemergeBasis::ReviewFix,
            automatic_merges: 1,
        }) if head == FIXED_1
    ));
    assert_eq!(scene.executor.merges(), vec![Some(FIXED_1.to_owned())]);

    let calls = reviewer.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, APPROVED);
    assert_eq!(calls[0].1, FIXED_1);
    assert_eq!(calls[0].2.finding_files, vec!["src/a.rs".to_owned()]);

    let active = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR)
        .unwrap()
        .unwrap();
    assert_eq!(active.reason, None);
    assert_eq!(active.decided_head_sha.as_deref(), Some(FIXED_1));
    assert_eq!(
        active.detail.as_deref(),
        Some(format!("{MERGE_INTENT_CONTINUED_REVIEW_FIX_PREFIX}Clarified the retry wording in `src/a.rs`.").as_str())
    );
}

#[tokio::test]
async fn significant_review_fix_holds_for_owner_decision_with_structured_explanation() {
    let scene = ReviewFixScene::new();
    let rev = scene.create_review_revision("prop_sig", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    scene.finish_revision_and_green_pr(&rev.id, FIXED_1);

    let finding = MergeRepairReview {
        summary: "The review fix changed public behavior in `src/a.rs` and needs your review.".into(),
        primary_concern: Some("The review fix widened retry admission beyond the approved behavior.".into()),
        items: vec![MergeRepairReviewItem {
            file: "src/a.rs".into(),
            description: "Changes public retry behavior beyond the review finding".into(),
        }],
        detail: "Inspect `src/a.rs` against the approved head before merging.".into(),
    };
    let reviewer = RecordingReviewFixReviewer::returning(Ok(Decision::StructuredNeedsReview(finding.clone())));
    let settled = settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true)
        .await
        .unwrap();
    assert_eq!(settled, Some(Settled::ReviewProgress));
    assert!(scene.executor.merges().is_empty());

    let held = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR)
        .unwrap()
        .expect("significant review fix must hold the standing intent for owner decision");
    assert_eq!(held.status, MERGE_INTENT_ACTIVE);
    assert_eq!(
        held.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    assert_eq!(held.decided_head_sha.as_deref(), Some(FIXED_1));
    assert!(held.detail.as_deref().unwrap().contains(&finding.summary));
    assert_eq!(
        scene.open_decision_chores().len(),
        1,
        "significant review fix must raise an owner decision chore"
    );

    let tree = scene.db.get_work_tree(&scene.candidate.product_id).unwrap();
    let card = tree
        .chores
        .iter()
        .find(|c| c.id == scene.candidate.work_item_id)
        .unwrap();
    let popover = card.merge_popover_status.as_ref().expect("popover populated");
    assert_eq!(popover.summary, "Merge: review needed");
    assert_eq!(popover.tone, "attention");
    assert_eq!(popover.repair_review.as_ref(), Some(&finding));
}

#[tokio::test]
async fn unclassifiable_review_fix_fails_closed_with_owner_decision() {
    let scene = ReviewFixScene::new();
    let rev = scene.create_review_revision("prop_unclass", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    scene.finish_revision_and_green_pr(&rev.id, FIXED_1);

    // UnconfiguredReviewer inherits the fail-closed default on RepairReview::assess_review_fix.
    let settled = settle_with_options(
        &scene.db,
        &scene.candidate,
        &scene.executor,
        &UnconfiguredReviewer,
        true,
    )
    .await
    .unwrap();
    assert_eq!(settled, Some(Settled::ReviewProgress));
    assert!(scene.executor.merges().is_empty());
    let held = scene.on_card().unwrap();
    assert_eq!(held.status, MERGE_INTENT_ACTIVE);
    assert_eq!(
        held.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    assert_eq!(
        scene.open_decision_chores().len(),
        1,
        "unclassifiable review fix must raise an owner decision chore"
    );
}

#[tokio::test]
async fn review_fix_failure_backs_off_and_holds_for_owner_decision_after_three_attempts() {
    let scene = ReviewFixScene::new();
    let rev = scene.create_review_revision("prop_retry", "Review findings", "src/a.rs", true);
    scene.finish_revision_and_green_pr(&rev.id, FIXED_1);
    let reviewer = RecordingReviewFixReviewer::returning(Err(TransientFailure("service unavailable".into())));
    for attempt in 1..=3 {
        for _ in 0..2 {
            settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true)
                .await
                .unwrap();
        }
        assert_eq!(reviewer.calls().len(), attempt);
        if attempt < 3 {
            assert_ne!(
                scene.on_card().unwrap().reason.as_deref(),
                Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
            );
            assert_ne!(scene.on_card().unwrap().status, MERGE_INTENT_NEEDS_REVIEW);
            scene
                .db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE merge_intent_review_attempts SET last_attempt = last_attempt - 300",
                    [],
                )
                .unwrap();
        }
    }
    let held = scene.on_card().unwrap();
    assert_eq!(held.status, MERGE_INTENT_ACTIVE);
    assert_eq!(
        held.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    assert!(
        held.detail
            .unwrap()
            .contains("significance review of the review fix failed three times: service unavailable")
    );
    assert_eq!(
        scene.open_decision_chores().len(),
        1,
        "three transient failures must raise an owner decision chore instead of ending as no_decision"
    );
    assert!(scene.executor.merges().is_empty());
}

#[tokio::test]
async fn flag_off_keeps_current_behaviour_at_creation_and_mid_hold() {
    // 1. Flag off at revision creation: immediately ends request with today's text.
    let off_scene = ReviewFixScene::new();
    let _rev = off_scene.create_review_revision("prop_off", "PR #4330 review: 1 finding(s)", "src/a.rs", false);
    assert!(
        off_scene
            .db
            .active_merge_intent(&off_scene.candidate.work_item_id, PR)
            .unwrap()
            .is_none()
    );
    let ended = off_scene.on_card().unwrap();
    assert_eq!(ended.status, MERGE_INTENT_INVALIDATED);
    assert_eq!(
        ended.reason.as_deref(),
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
    );
    assert!(
        ended
            .detail
            .as_deref()
            .unwrap()
            .contains("The revision that ended this request was “PR #4330 review: 1 finding(s)”")
    );

    // 2. Flag turned OFF mid-hold before settlement: ends request without calling reviewer or merging.
    let mid_scene = ReviewFixScene::new();
    let rev = mid_scene.create_review_revision("prop_mid", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    mid_scene.finish_revision_and_green_pr(&rev.id, FIXED_1);
    let reviewer = RecordingReviewFixReviewer::returning(Ok(Decision::Equivalent("minor".into())));
    let settled = settle_with_options(
        &mid_scene.db,
        &mid_scene.candidate,
        &mid_scene.executor,
        &reviewer,
        false,
    )
    .await
    .unwrap();
    assert!(matches!(settled, Some(Settled::Ended(_))));
    assert!(mid_scene.executor.merges().is_empty());
    assert!(reviewer.calls().is_empty());
    let ended = mid_scene.on_card().unwrap();
    assert_eq!(ended.status, MERGE_INTENT_INVALIDATED);
    assert_eq!(
        ended.reason.as_deref(),
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
    );
    assert!(
        ended
            .detail
            .as_deref()
            .unwrap()
            .contains("PR #4330 review: 1 finding(s)")
    );
}

#[tokio::test]
async fn second_revision_during_hold_handles_both_review_fix_and_human_revision() {
    // 1. A second automatic review-finding revision keeps the hold and evaluates
    //    the cumulative diff against the original APPROVED head with union finding files.
    let scene = ReviewFixScene::new();
    let rev1 = scene.create_review_revision("prop_r1", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    let rev2 = scene.create_review_revision("prop_r2", "PR #4330 review: 1 finding(s) (round 2)", "src/b.rs", true);
    assert!(
        scene
            .db
            .active_merge_intent(&scene.candidate.work_item_id, PR)
            .unwrap()
            .is_some()
    );
    scene.finish_revision_and_green_pr(&rev1.id, FIXED_1);
    let reviewer = RecordingReviewFixReviewer::returning(Ok(Decision::Equivalent(
        "Updated wording in `src/a.rs` and `src/b.rs`.".into(),
    )));
    // While rev2 is still pending, settlement must wait and not remerge.
    let while_pending = settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true)
        .await
        .unwrap();
    assert!(while_pending.is_none());
    assert!(scene.executor.merges().is_empty());

    // Once rev2 finishes at FIXED_2, settlement compares APPROVED -> FIXED_2 with both finding files.
    scene.finish_revision_and_green_pr(&rev2.id, FIXED_2);
    let settled = settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true)
        .await
        .unwrap();
    assert!(matches!(
        settled,
        Some(Settled::Remerged {
            ref head,
            basis: RemergeBasis::ReviewFix,
            ..
        }) if head == FIXED_2
    ));
    let calls = reviewer.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, APPROVED);
    assert_eq!(calls[0].1, FIXED_2);
    assert_eq!(
        calls[0].2.finding_files,
        vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()]
    );

    // 2. A human-requested revision created during the hold immediately invalidates it.
    let human_scene = ReviewFixScene::new();
    let _rev1 = human_scene.create_review_revision("prop_h1", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    human_scene
        .db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&human_scene.candidate.work_item_id)
                .name("Human follow-up")
                .description("Also refactor module")
                .created_via("operator")
                .autostart(false)
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    assert!(
        human_scene
            .db
            .active_merge_intent(&human_scene.candidate.work_item_id, PR)
            .unwrap()
            .is_none()
    );
    let ended = human_scene.on_card().unwrap();
    assert_eq!(ended.status, MERGE_INTENT_INVALIDATED);
    assert_eq!(
        ended.reason.as_deref(),
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
    );
}

#[tokio::test]
async fn human_cancellation_during_hold_never_reapplies_merge() {
    // 1. Moving the card out of review during the hold withdraws the request permanently.
    let move_scene = ReviewFixScene::new();
    let rev = move_scene.create_review_revision("prop_c1", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    move_scene
        .db
        .update_work_item(
            &move_scene.candidate.work_item_id,
            WorkItemPatch {
                status: Some("active".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(
        move_scene
            .db
            .active_merge_intent(&move_scene.candidate.work_item_id, PR)
            .unwrap()
            .is_none()
    );
    move_scene
        .db
        .update_work_item(
            &move_scene.candidate.work_item_id,
            WorkItemPatch {
                status: Some("in_review".into()),
                ..Default::default()
            },
        )
        .unwrap();
    move_scene.finish_revision_and_green_pr(&rev.id, FIXED_1);
    let reviewer = RecordingReviewFixReviewer::returning(Ok(Decision::Equivalent("minor".into())));
    let settled = settle_with_options(
        &move_scene.db,
        &move_scene.candidate,
        &move_scene.executor,
        &reviewer,
        true,
    )
    .await
    .unwrap();
    assert!(settled.is_none());
    assert!(move_scene.executor.merges().is_empty());
    assert!(reviewer.calls().is_empty());
    let stored_status: String = move_scene
        .db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM merge_intents WHERE work_item_id = ?1 ORDER BY created_at DESC LIMIT 1",
            [&move_scene.candidate.work_item_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored_status, MERGE_INTENT_WITHDRAWN);

    // 2. Parking during the hold invalidates the request even if unparked before settlement.
    let park_scene = ReviewFixScene::new();
    let rev = park_scene.create_review_revision("prop_c2", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    park_scene
        .db
        .park_work_item_as_actor(&park_scene.candidate.work_item_id, true, Some("hold off"), "human")
        .unwrap();
    park_scene
        .db
        .park_work_item_as_actor(&park_scene.candidate.work_item_id, false, None, "human")
        .unwrap();
    park_scene.finish_revision_and_green_pr(&rev.id, FIXED_1);
    let settled = settle_with_options(
        &park_scene.db,
        &park_scene.candidate,
        &park_scene.executor,
        &reviewer,
        true,
    )
    .await
    .unwrap();
    assert!(settled.is_none());
    assert!(park_scene.executor.merges().is_empty());
}

struct NewRevisionDuringAssessment<'a>(&'a ReviewFixScene);

#[async_trait::async_trait]
impl RepairReview for NewRevisionDuringAssessment<'_> {
    async fn assess_for_ready(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &boss_engine_merge_intent_review::RepairReviewContext,
    ) -> Result<Decision, TransientFailure> {
        panic!("unexpected conflict assessment")
    }

    async fn assess_review_fix(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &ReviewFixContext,
    ) -> Result<Decision, TransientFailure> {
        self.0
            .create_review_revision("prop_race", "Second review finding", "src/b.rs", true);
        Ok(Decision::Equivalent("Clarified the wording.".into()))
    }
}

#[tokio::test]
async fn stale_assessment_preserves_new_revision_hold_without_merging() {
    let scene = ReviewFixScene::new();
    let revision = scene.create_review_revision("prop_first", "First review finding", "src/a.rs", true);
    scene.finish_revision_and_green_pr(&revision.id, FIXED_1);
    let generation = scene
        .db
        .merge_intent_revision_generation(&scene.candidate.work_item_id)
        .unwrap();
    let result = settle_with_options(
        &scene.db,
        &scene.candidate,
        &scene.executor,
        &NewRevisionDuringAssessment(&scene),
        true,
    )
    .await
    .unwrap();
    assert!(matches!(result, Some(Settled::ReviewProgress)));
    assert!(scene.executor.merges().is_empty());
    assert!(
        !scene
            .db
            .record_merge_intent_review_fix_continued(
                &scene
                    .db
                    .active_merge_intent(&scene.candidate.work_item_id, PR)
                    .unwrap()
                    .unwrap()
                    .id,
                FIXED_1,
                "Stale classification.",
                generation,
            )
            .unwrap(),
        "the database must independently refuse to clear a newer hold"
    );

    let held = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR)
        .unwrap()
        .unwrap();
    assert_eq!(held.reason.as_deref(), Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX));
}

#[tokio::test]
async fn disabling_flag_after_continuation_preserves_the_reviewed_request() {
    let scene = ReviewFixScene::new();
    let revision = scene.create_review_revision("prop_flag", "Review finding", "src/a.rs", true);
    scene.finish_revision_and_green_pr(&revision.id, FIXED_1);
    let reviewer = RecordingReviewFixReviewer::returning(Ok(Decision::Equivalent("Clarified the wording.".into())));
    settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true)
        .await
        .unwrap();
    // Simulate a later queue eviction. The live submission must no longer
    // short-circuit settlement before it evaluates the standing request.
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE github_merge_intents SET status = 'cancelled' WHERE work_item_id = ?1",
            [&scene.candidate.work_item_id],
        )
        .unwrap();
    scene
        .db
        .set_task_merge_queue_state(&scene.candidate.work_item_id, None, None)
        .unwrap();
    // Settlement on a later clean probe must honor the already recorded decision.
    let result = settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, false)
        .await
        .unwrap();
    assert!(matches!(result, Some(Settled::Remerged { .. })), "{result:?}");
    let active = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR)
        .unwrap()
        .unwrap();
    assert_eq!(active.decided_head_sha.as_deref(), Some(FIXED_1));
    assert_ne!(
        active.reason.as_deref(),
        Some(MERGE_INTENT_REASON_NON_REMEDIATION_REVISION)
    );
}

#[tokio::test]
async fn trivial_diff_noop_skip_after_conflict_repair_and_recovered_review_batch_continues_merge() {
    const OLD_CI_TRIGGER: &str = "229e4dc5229e4dc5229e4dc5229e4dc5229e4dc5";
    const APPROVED_5280: &str = "657155eb22069be989bf3ea2f0179d22ea7b6b0e";
    const CONFLICT_5280: &str = "46e2235046e2235046e2235046e2235046e22350";
    const TRIVIAL_5280: &str = "b48df3e20ca73b380bb60b0fc718e42865354b51";

    for approve_at_completion in [false, true] {
        let scene = ReviewFixScene::new();
        let root_id = scene.candidate.work_item_id.clone();

        // Reposition the fixture's approved baseline to mono#5280's approved SHA
        // with a clean verdict recorded on that head.
        scene
            .db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = ?2, last_reviewed_sha = ?2 WHERE id = ?1",
                rusqlite::params![root_id, APPROVED_5280],
            )
            .unwrap();
        scene
            .db
            .connect()
            .unwrap()
            .execute(
                "UPDATE merge_intents SET approved_head_sha = ?2 WHERE work_item_id = ?1",
                rusqlite::params![root_id, APPROVED_5280],
            )
            .unwrap();
        scene
            .db
            .connect()
            .unwrap()
            .execute(
                "UPDATE github_merge_intents SET head_sha = ?2 WHERE work_item_id = ?1",
                rusqlite::params![root_id, APPROVED_5280],
            )
            .unwrap();
        let initial_review = scene
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&root_id)
                    .kind(ExecutionKind::PrReview)
                    .status(crate::work::ExecutionStatus::Running)
                    .pr_url(PR)
                    .build(),
            )
            .unwrap();
        scene
            .db
            .record_worker_pr_completion(
                &initial_review.id,
                PR,
                Some(APPROVED_5280),
                None,
                crate::work::WorkerPrCompletionTarget::InReview,
                Some(crate::work::ReviewVerdictInput {
                    head_sha: Some(APPROVED_5280.to_owned()),
                    findings_count: 0,
                    revision_warranted: false,
                    gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
                }),
            )
            .unwrap();

        // Leave an older-head non-queue CI remediation row orphaned in `running`
        // (with no live worker) to ensure settlement retires it cleanly.
        let stale_ci = scene
            .db
            .insert_ci_remediation(
                crate::work::CiRemediationInsertInput::builder()
                    .product_id(&scene.candidate.product_id)
                    .work_item_id(&root_id)
                    .pr_url(PR)
                    .pr_number(4330)
                    .head_branch("feature")
                    .head_sha_at_trigger(OLD_CI_TRIGGER)
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks(r#"[{"name":"checks","target_url":"https://buildkite.com/example/0"}]"#)
                    .failure_kind("pr_branch_ci")
                    .build(),
            )
            .unwrap()
            .unwrap();
        scene
            .db
            .connect()
            .unwrap()
            .execute(
                "UPDATE ci_remediations SET status = 'running' WHERE id = ?1",
                [&stale_ci.id],
            )
            .unwrap();

        // Revision #3: conflict resolution moves APPROVED_5280 -> CONFLICT_5280 and disarms auto-merge.
        let conflict = scene
            .db
            .insert_conflict_resolution(
                crate::work::ConflictResolutionInsertInput::builder()
                    .product_id(&scene.candidate.product_id)
                    .work_item_id(&root_id)
                    .pr_url(PR)
                    .pr_number(4330)
                    .head_branch("feature")
                    .base_branch("main")
                    .head_sha_before(APPROVED_5280)
                    .build(),
            )
            .unwrap()
            .unwrap();
        let conflict_rev = scene
            .db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root_id)
                    .name("Resolve merge conflict")
                    .description("Rebase onto main")
                    .created_via(format!(
                        "{}{}",
                        boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX,
                        conflict.id
                    ))
                    .autostart(false)
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        scene
            .db
            .set_conflict_resolution_revision_task_id(&conflict.id, &conflict_rev.id)
            .unwrap();
        let conflict_exec = scene
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&conflict_rev.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(crate::work::ExecutionStatus::Running)
                    .pr_url(PR)
                    .build(),
            )
            .unwrap();
        scene
            .db
            .record_worker_pr_completion(
                &conflict_exec.id,
                PR,
                Some(CONFLICT_5280),
                None,
                crate::work::WorkerPrCompletionTarget::InReview,
                None,
            )
            .unwrap();
        scene
            .db
            .mark_conflict_resolution_succeeded(&conflict.id, Some(CONFLICT_5280))
            .unwrap();
        scene.db.retire_github_merge_intent(&root_id, PR, "dequeued").unwrap();

        // Pre-merge review attempt 1 on CONFLICT_5280 fails pre-start (lease DNS failure),
        // then recovered attempt 2 completes with 1 finding and creates Revision #4.
        let failed_review = scene
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&root_id)
                    .kind(ExecutionKind::PrReview)
                    .status(crate::work::ExecutionStatus::Abandoned)
                    .pr_url(PR)
                    .build(),
            )
            .unwrap();
        assert_eq!(failed_review.status, crate::work::ExecutionStatus::Abandoned);

        let recovered_review = scene
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&root_id)
                    .kind(ExecutionKind::PrReview)
                    .status(crate::work::ExecutionStatus::Running)
                    .pr_url(PR)
                    .build(),
            )
            .unwrap();
        scene
            .db
            .record_worker_pr_completion(
                &recovered_review.id,
                PR,
                Some(CONFLICT_5280),
                None,
                crate::work::WorkerPrCompletionTarget::InReview,
                Some(crate::work::ReviewVerdictInput {
                    head_sha: Some(CONFLICT_5280.to_owned()),
                    findings_count: 1,
                    revision_warranted: true,
                    gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
                }),
            )
            .unwrap();
        let fix_rev = scene.create_review_revision("prop_5280", "PR #4330 review: 1 finding(s)", "docs/guide.md", true);

        let held = scene
            .db
            .active_merge_intent(&root_id, PR)
            .unwrap()
            .expect("merge intent held in waiting_for_review_fix");
        assert_eq!(held.reason.as_deref(), Some(MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX));
        assert_eq!(held.approved_head_sha.as_deref(), Some(APPROVED_5280));

        // Revision #4 pushes a 5-line trivial diff (`TRIVIAL_5280`) and completion's
        // size gate records `skipped_noop` without moving `last_reviewed_sha` (which
        // stays at `CONFLICT_5280`).
        let fix_exec = scene
            .db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&fix_rev.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(crate::work::ExecutionStatus::Running)
                    .repo_remote_url("https://github.com/spinyfin/mono.git")
                    .pr_url(PR)
                    .build(),
            )
            .unwrap();
        scene
            .db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed', pr_head_before = ?2, pr_head_after = ?3, finished_at = strftime('%s', 'now') WHERE id = ?1",
                rusqlite::params![fix_exec.id, CONFLICT_5280, TRIVIAL_5280],
            )
            .unwrap();
        scene
            .db
            .update_work_item(
                &fix_rev.id,
                WorkItemPatch {
                    status: Some("in_review".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        scene
            .db
            .record_settled_review_skip(
                &fix_exec.id,
                &root_id,
                Some(TRIVIAL_5280),
                crate::work::REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
                None,
                Some("trivial_diff"),
            )
            .unwrap();
        let _ = scene.db.complete_merge_disarm(&root_id, PR);
        // Leave `last_reviewed_sha` at CONFLICT_5280 (just like `record_settled_review_skip` does)
        // and leave a stale `merge_queue_state = 'queued'` presentation marker on `tasks`.
        scene
            .db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_head_sha = ?2, pr_mergeable_state = 'mergeable',
                                  ci_required_state = 'success', last_reviewed_sha = ?3,
                                  merge_queue_state = 'queued'
                 WHERE id = ?1",
                rusqlite::params![root_id, TRIVIAL_5280, CONFLICT_5280],
            )
            .unwrap();

        scene
            .db
            .retire_settled_remediation_attempts_for_clean_head(&root_id, PR, TRIVIAL_5280)
            .unwrap();
        if approve_at_completion {
            assert!(
                scene
                    .db
                    .approve_merge_intent_after_trivial_review_fix_skip(
                        &root_id,
                        PR,
                        TRIVIAL_5280,
                        Some("trivial_diff"),
                        true,
                        true,
                    )
                    .unwrap()
            );
        }

        // UnconfiguredReviewer panics/fails closed if assess_review_fix is called;
        // trivial_diff noop skip must advance approved_head_sha to TRIVIAL_5280 and re-arm directly.
        let settled = settle_with_options(
            &scene.db,
            &scene.candidate,
            &scene.executor,
            &UnconfiguredReviewer,
            true,
        )
        .await
        .unwrap();
        assert!(
            matches!(
                settled,
                Some(Settled::Remerged {
                    ref head,
                    automatic_merges: 1,
                    ..
                }) if head == TRIVIAL_5280
            ),
            "approve_at_completion={approve_at_completion}: got {settled:?}"
        );
        assert_eq!(scene.executor.merges(), vec![Some(TRIVIAL_5280.to_owned())]);

        let active = scene.db.active_merge_intent(&root_id, PR).unwrap().unwrap();
        assert_eq!(active.reason, None);
        assert_eq!(active.approved_head_sha.as_deref(), Some(TRIVIAL_5280));
        assert_eq!(active.decided_head_sha.as_deref(), Some(TRIVIAL_5280));
        assert!(
            active
                .detail
                .as_deref()
                .unwrap_or_default()
                .starts_with(MERGE_INTENT_CONTINUED_REVIEW_FIX_PREFIX),
            "detail={:?}",
            active.detail
        );
        assert_eq!(
            scene.db.get_ci_remediation(&stale_ci.id).unwrap().unwrap().status,
            "succeeded",
            "orphaned older-head CI remediation row must be retired on clean head"
        );
    }
}

const CONFLICT_HEAD: &str = "46e2235046e2235046e2235046e2235046e22350";
const REVIEW_FIXED: &str = "b48df3e20ca73b380bb60b0fc718e42865354b51";

/// A review fix on top of a conflict repair that was itself AI-reviewed, so the
/// review fix is judged from `CONFLICT_HEAD` rather than the approved head.
fn post_conflict_review_fix_scene() -> ReviewFixScene {
    let scene = ReviewFixScene::new();
    let root_id = scene.candidate.work_item_id.clone();

    let conflict = scene
        .db
        .insert_conflict_resolution(
            crate::work::ConflictResolutionInsertInput::builder()
                .product_id(&scene.candidate.product_id)
                .work_item_id(&root_id)
                .pr_url(PR)
                .pr_number(4330)
                .head_branch("feature")
                .base_branch("main")
                .head_sha_before(APPROVED)
                .build(),
        )
        .unwrap()
        .unwrap();
    scene
        .db
        .mark_conflict_resolution_succeeded(&conflict.id, Some(CONFLICT_HEAD))
        .unwrap();

    let review_exec = scene
        .db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root_id)
                .kind(ExecutionKind::PrReview)
                .status(crate::work::ExecutionStatus::Running)
                .pr_url(PR)
                .build(),
        )
        .unwrap();
    scene
        .db
        .record_worker_pr_completion(
            &review_exec.id,
            PR,
            Some(CONFLICT_HEAD),
            None,
            crate::work::WorkerPrCompletionTarget::InReview,
            Some(crate::work::ReviewVerdictInput {
                head_sha: Some(CONFLICT_HEAD.to_owned()),
                findings_count: 1,
                revision_warranted: true,
                gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            }),
        )
        .unwrap();
    let rev = scene.create_review_revision("prop_post_conflict", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_verdicts SET revision_task_id = ?2 WHERE execution_id = ?1",
            rusqlite::params![review_exec.id, rev.id],
        )
        .unwrap();

    // Non-trivial review fix pushes REVIEW_FIXED and passes a full AI review (`completed_clean`).
    scene.finish_revision_and_green_pr(&rev.id, REVIEW_FIXED);
    let clean_review = scene
        .db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root_id)
                .kind(ExecutionKind::PrReview)
                .status(crate::work::ExecutionStatus::Running)
                .pr_url(PR)
                .build(),
        )
        .unwrap();
    scene
        .db
        .record_worker_pr_completion(
            &clean_review.id,
            PR,
            Some(REVIEW_FIXED),
            None,
            crate::work::WorkerPrCompletionTarget::InReview,
            Some(crate::work::ReviewVerdictInput {
                head_sha: Some(REVIEW_FIXED.to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::work::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            }),
        )
        .unwrap();

    scene
}

#[tokio::test]
async fn full_review_fix_after_reviewed_conflict_repair_compares_against_post_repair_baseline() {
    let scene = post_conflict_review_fix_scene();

    let reviewer =
        RecordingReviewFixReviewer::returning(Ok(Decision::Equivalent("Adjusted `src/a.rs` per the finding.".into())));
    let settled = settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true)
        .await
        .unwrap();
    assert!(matches!(
        settled,
        Some(Settled::Remerged {
            ref head,
            basis: RemergeBasis::ReviewFix,
            ..
        }) if head == REVIEW_FIXED
    ));
    let calls = reviewer.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].0, CONFLICT_HEAD,
        "assess_review_fix must compare against the AI-reviewed post-conflict head rather than blaming the review fix for conflict-resolution files"
    );
    assert_eq!(calls[0].1, REVIEW_FIXED);
}

#[tokio::test]
async fn in_review_revision_without_completed_execution_concludes_instead_of_hanging_in_hold() {
    let scene = ReviewFixScene::new();
    let rev = scene.create_review_revision("prop_abandoned", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    let exec = scene
        .db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&rev.id)
                .kind(ExecutionKind::RevisionImplementation)
                .status(crate::work::ExecutionStatus::Abandoned)
                .pr_url(PR)
                .build(),
        )
        .unwrap();
    assert_eq!(exec.status, crate::work::ExecutionStatus::Abandoned);
    scene
        .db
        .update_work_item(
            &rev.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let _ = scene.db.complete_merge_disarm(&scene.candidate.work_item_id, PR);
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2, pr_mergeable_state = 'mergeable',
                              ci_required_state = 'success', last_reviewed_sha = ?2
             WHERE id = ?1",
            rusqlite::params![scene.candidate.work_item_id, FIXED_1],
        )
        .unwrap();

    let held = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR)
        .unwrap()
        .unwrap();
    assert!(
        !scene.db.merge_intent_repair_pending(&held).unwrap(),
        "an in_review revision with zero live executions must not wedge merge_intent_repair_pending forever"
    );

    let settled = settle_with_options(
        &scene.db,
        &scene.candidate,
        &scene.executor,
        &UnconfiguredReviewer,
        true,
    )
    .await
    .unwrap();
    assert!(matches!(settled, Some(Settled::Ended(_))), "got {settled:?}");
    assert!(scene.executor.merges().is_empty());
    let ended = scene.on_card().unwrap();
    assert_eq!(ended.status, MERGE_INTENT_NEEDS_REVIEW);
}

#[tokio::test]
async fn review_fix_settlement_flag_off_disables_trivial_skip_auto_approval() {
    let scene = ReviewFixScene::new();
    scene.db.set_merge_intent_review_fix_settlement(false).unwrap();
    let rev = scene.create_review_revision("prop_flag_off", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    scene.finish_revision_and_green_pr(&rev.id, FIXED_1);
    let fix_exec_id = scene
        .db
        .list_executions(Some(&rev.id))
        .unwrap()
        .into_iter()
        .find(|e| e.kind == ExecutionKind::RevisionImplementation)
        .unwrap()
        .id;
    scene
        .db
        .record_settled_review_skip(
            &fix_exec_id,
            &scene.candidate.work_item_id,
            Some(FIXED_1),
            crate::work::REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
            None,
            None,
        )
        .unwrap();

    assert!(
        !scene
            .db
            .approve_merge_intent_after_trivial_review_fix_skip(
                &scene.candidate.work_item_id,
                PR,
                FIXED_1,
                Some("trivial_diff"),
                true,
                true,
            )
            .unwrap(),
        "flag off must disable trivial-skip auto-approval"
    );
    let reviewer = RecordingReviewFixReviewer::returning(Ok(Decision::Equivalent("Clarified wording.".into())));
    let settled = settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true)
        .await
        .unwrap();
    assert!(matches!(settled, Some(Settled::Remerged { .. })));
    assert_eq!(
        reviewer.calls().len(),
        1,
        "flag off falls back to running assess_review_fix"
    );
}

#[path = "merge_intent_review_fix_guard_tests.rs"]
mod guard_tests;

/// A held Trunk submission, cancelled by the poller, is handed back to it for
/// resubmission once the fixed head clears the gates, and only once.
#[tokio::test]
async fn released_review_fix_hold_owes_trunk_one_resubmission() {
    let scene = ReviewFixScene::new();
    let id = &scene.candidate.work_item_id;
    scene
        .db
        .set_product_merge_mechanism(&scene.candidate.product_id, Some("trunk_queue"))
        .unwrap();
    scene
        .db
        .insert_trunk_merge_intent(
            boss_work_db::TrunkMergeIntentInsertInput::builder()
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(4330)
                .repo("spinyfin/mono")
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .expect("submission");
    let rev = scene.create_review_revision("prop_trunk", "Review findings", "src/a.rs", true);
    let submission_state = || {
        scene
            .db
            .get_active_trunk_merge_intent(id)
            .unwrap()
            .expect("submission kept")
            .last_trunk_state
    };
    assert_eq!(
        submission_state().as_deref(),
        Some(boss_work_db::TRUNK_INTENT_HELD_FOR_REVIEW)
    );
    // The poller confirms the cancel at Trunk.
    let intent = scene.db.get_active_trunk_merge_intent(id).unwrap().unwrap();
    scene
        .db
        .record_trunk_merge_intent_state(&intent.id, boss_work_db::TRUNK_INTENT_HELD_CANCELLED)
        .unwrap();

    let reviewer = RecordingReviewFixReviewer::returning(Ok(Decision::Equivalent("minor".into())));
    let settle = || settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true);
    settle().await.unwrap();
    assert_eq!(
        submission_state().as_deref(),
        Some(boss_work_db::TRUNK_INTENT_HELD_CANCELLED),
        "the fix has not landed yet"
    );

    scene.finish_revision_and_green_pr(&rev.id, FIXED_1);
    assert!(settle().await.unwrap().is_some());
    assert_eq!(
        submission_state().as_deref(),
        Some(boss_work_db::TRUNK_INTENT_AWAITING_RESUBMIT)
    );
    assert!(settle().await.unwrap().is_none());
    assert!(
        scene.executor.merges().is_empty(),
        "Trunk products never merge directly"
    );
}

/// A hold or withdrawal that lands after the settle step read a parked
/// submission owns it: the card must not claim it is queued.
#[tokio::test]
async fn a_parked_submission_that_changed_is_not_shown_as_queued() {
    let scene = ReviewFixScene::new();
    let id = &scene.candidate.work_item_id;
    let parked = scene
        .db
        .insert_trunk_merge_intent(
            boss_work_db::TrunkMergeIntentInsertInput::builder()
                .work_item_id(id)
                .pr_url(PR)
                .pr_number(4330)
                .repo("spinyfin/mono")
                .target_branch("main")
                .initial_trunk_state(boss_work_db::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
                .build(),
        )
        .unwrap()
        .expect("submission");
    scene
        .db
        .record_trunk_merge_intent_state(&parked.id, boss_work_db::TRUNK_INTENT_HELD_FOR_REVIEW)
        .unwrap();
    scene.db.set_task_merge_queue_state(id, None, None).unwrap();

    assert!(!requeue_parked_submission(&scene.db, id, &parked).unwrap());

    let WorkItem::Chore(task) = scene.db.get_work_item(id).unwrap() else {
        panic!("expected a chore");
    };
    assert_ne!(task.merge_queue_state.as_deref(), Some("queued"));
}

#[tokio::test]
async fn a_background_review_fix_is_found_again_under_its_distinct_baseline() {
    use super::background_test_support::{background, finished};

    let scene = post_conflict_review_fix_scene();
    let inner = std::sync::Arc::new(RecordingReviewFixReviewer::returning(Ok(Decision::Equivalent(
        "Adjusted `src/a.rs` per the finding.".into(),
    ))));
    let reviewer = background(&scene.db, inner.clone());
    let pass = || settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true);
    let attempts = || -> i64 {
        scene
            .db
            .connect()
            .unwrap()
            .query_row(
                "SELECT attempts FROM merge_intent_review_attempts WHERE head_sha = ?1",
                [REVIEW_FIXED],
                |row| row.get(0),
            )
            .unwrap()
    };

    assert!(pass().await.unwrap().is_none());
    // A second pass while it runs starts nothing and claims nothing.
    assert!(pass().await.unwrap().is_none());
    assert_eq!(attempts(), 1);
    finished(&reviewer, PR, CONFLICT_HEAD, REVIEW_FIXED).await;
    assert!(matches!(
        pass().await.unwrap(),
        Some(Settled::Remerged { ref head, .. }) if head == REVIEW_FIXED
    ));

    assert_eq!(attempts(), 1);
    assert_eq!(inner.calls().len(), 1);
    assert_eq!(inner.calls()[0].0, CONFLICT_HEAD);
}

#[tokio::test]
async fn deleting_open_decision_chore_recovers_on_next_settle() {
    let scene = ReviewFixScene::new();
    let rev = scene.create_review_revision("prop_orphan", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    scene.finish_revision_and_green_pr(&rev.id, FIXED_1);

    let reviewer = RecordingReviewFixReviewer::returning(Ok(Decision::NeedsReview(
        "The review fix widened retry behavior.".into(),
    )));
    let first = settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true)
        .await
        .unwrap();
    assert_eq!(first, Some(Settled::ReviewProgress));
    let first_chore = scene.open_decision_chores()[0].clone();
    if let Ok(directory) = std::env::var("TEST_UNDECLARED_OUTPUTS_DIR") {
        let tree = scene.db.get_work_tree(&scene.candidate.product_id).unwrap();
        let card = tree
            .chores
            .iter()
            .find(|card| card.id == scene.candidate.work_item_id)
            .unwrap();
        std::fs::write(
            std::path::Path::new(&directory).join("review-fix-owner-hold.json"),
            serde_json::to_vec_pretty(&serde_json::json!({"task": card})).unwrap(),
        )
        .unwrap();
    }

    // Delete the decision chore outside answer/dismiss.
    scene.db.delete_work_item(&first_chore.id).unwrap();
    assert!(scene.open_decision_chores().is_empty());

    // The next settle must reconcile the orphaned awaiting_owner_decision hold,
    // preserve its review result and raise the same question on a fresh chore.
    let recovered = settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true)
        .await
        .unwrap();
    assert_eq!(recovered, None, "restored owner decision must keep settlement waiting");
    assert_eq!(
        reviewer.calls().len(),
        1,
        "reconciling an orphaned hold must preserve the original review"
    );
    let reopened = scene.open_decision_chores();
    assert_eq!(reopened.len(), 1, "a fresh decision chore must be raised");
    assert_ne!(reopened[0].id, first_chore.id);
    assert_eq!(reopened[0].description, first_chore.description);
    assert!(
        scene
            .on_card()
            .unwrap()
            .detail
            .unwrap()
            .contains("widened retry behavior")
    );
    assert!(scene.executor.merges().is_empty());
}

#[tokio::test]
async fn resume_answer_without_active_intent_preserves_operator_answer_attribution() {
    let scene = ReviewFixScene::new();
    let rev = scene.create_review_revision("prop_resume", "PR #4330 review: 1 finding(s)", "src/a.rs", true);
    scene.finish_revision_and_green_pr(&rev.id, FIXED_1);

    let reviewer = RecordingReviewFixReviewer::returning(Ok(Decision::NeedsReview(
        "The review fix widened retry behavior.".into(),
    )));
    settle_with_options(&scene.db, &scene.candidate, &scene.executor, &reviewer, true)
        .await
        .unwrap();
    let decision = scene.open_decision_chores()[0].clone();

    // End the active intent directly so Resume takes the record-new-intent branch.
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE merge_intents SET status = 'lapsed', reason = 'attempt_ended', ended_at = '1' WHERE work_item_id = ?1",
            [&scene.candidate.work_item_id],
        )
        .unwrap();
    assert!(
        scene
            .db
            .active_merge_intent(&scene.candidate.work_item_id, PR)
            .unwrap()
            .is_none()
    );

    scene
        .db
        .answer_operator_question(
            &decision.id,
            boss_protocol::OperatorAnswer::MultipleChoice {
                value: crate::work::merge_intent_decision::CHOICE_MERGE_PR.to_owned(),
            },
        )
        .unwrap();

    let standing = scene
        .db
        .active_merge_intent(&scene.candidate.work_item_id, PR)
        .unwrap()
        .expect("Resume must record a fresh active intent");
    assert_eq!(
        standing.reason.as_deref(),
        Some(crate::work::merge_intent_decision::OWNER_APPROVED_REMERGE_REASON)
    );
    let archived_by: Option<String> = scene
        .db
        .connect()
        .unwrap()
        .query_row("SELECT archived_by FROM tasks WHERE id = ?1", [&decision.id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_ne!(
        archived_by.as_deref(),
        Some("merge_intent_decision_retired"),
        "Resume decision chore must keep operator-answer attribution, not engine retirement"
    );
}

#[tokio::test]
async fn review_fix_owner_holds_survive_delta_review_recovery() {
    use crate::merge_flow_test_stubs::StubDeltaReviewDispatcher;
    for exhausted in [false, true] {
        let scene = ReviewFixScene::new();
        let rev = scene.create_review_revision("prop_delta_hold", "Review findings", "src/a.rs", true);
        scene.finish_revision_and_green_pr(&rev.id, FIXED_1);
        let reviewer = RecordingReviewFixReviewer::returning(if exhausted {
            Err(TransientFailure("service unavailable".into()))
        } else {
            Ok(Decision::StructuredNeedsReview(MergeRepairReview::fallback(
                "The fix widens retry admission.",
            )))
        });
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        let options = SettleOptions {
            auto_review_bounce: true,
            delta_ai_review: true,
            keep_minor_review_fix: true,
            review_wakeup: false,
        };
        for _ in 0..if exhausted { 3 } else { 1 } {
            settle_with_delta_options(
                &scene.db,
                &scene.candidate,
                &scene.executor,
                &reviewer,
                Some(&dispatcher),
                options,
            )
            .await
            .unwrap();
            scene
                .db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE merge_intent_review_attempts SET last_attempt = last_attempt - 300",
                    [],
                )
                .unwrap();
        }
        let original = scene.open_decision_chores();
        assert_eq!(original.len(), 1);
        for _ in 0..2 {
            settle_with_delta_options(
                &scene.db,
                &scene.candidate,
                &scene.executor,
                &reviewer,
                Some(&dispatcher),
                options,
            )
            .await
            .unwrap();
            let held = scene.on_card().unwrap();
            assert_eq!(
                held.reason.as_deref(),
                Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
            );
            assert_eq!(held.decided_head_sha.as_deref(), Some(FIXED_1));
            assert_eq!(scene.open_decision_chores()[0].id, original[0].id);
            assert!(dispatcher.dispatched().is_empty());
            assert!(scene.executor.merges().is_empty());
        }
    }
}
