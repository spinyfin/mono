use boss_work_db::WorkDbTestCreators;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use boss_engine_merge_intent_review::{Decision, OwnerJudgementEscalation, RepairReview, RepairReviewContext};
use boss_engine_merge_poller::ConflictHandling;
use boss_execution_contracts::NoopExecutionPublisher;
use boss_feature_flags::{FeatureFlagsStore, MERGE_INTENT_DELTA_AI_REVIEW_FLAG};
use boss_protocol::{
    CreateChoreInput, CreateExecutionInput, ExecutionKind, ExecutionStatus, MERGE_INTENT_ACTIVE,
    MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, MERGE_INTENT_REASON_AWAITING_OWNER_DECISION, MergeRepairReview,
    MergeRepairReviewItem, ProposalKind, ReviewBatchMemberRole, ReviewBatchPhase, TaskStatus, WorkItemPatch,
};
use boss_work_db::{
    CiRemediationInsertInput, FakePrStateChecker, GithubMergeIntentInsertInput, PrOpenState, PrPollStateInput,
    REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, ReviewBatchDispatch, ReviewVerdictInput, ReviewVerdictObservation,
    SubmitWorkerProposalInput,
};

use super::*;
use crate::merge_flow_test_stubs::StubDeltaReviewDispatcher;

const PR: &str = "https://github.com/acme/widget/pull/4652";
const APPROVED: &str = "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111";
const FIXED: &str = "bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222";
const REVISED: &str = "cccc3333cccc3333cccc3333cccc3333cccc3333";

fn ended_note(reason: boss_protocol::MergeRequestEndReason, count: usize) -> boss_protocol::MergeRequestEnded {
    let detail = match reason {
        boss_protocol::MergeRequestEndReason::OutsideScope => {
            "The automatic fix changed request handling beyond the approved PR. Review the changed files before requesting the merge again."
        }
        boss_protocol::MergeRequestEndReason::ReversedOwnerDecision => {
            "The automatic fix changed the recorded decision to reject unauthorized requests. Review this behavior before requesting the merge again."
        }
        boss_protocol::MergeRequestEndReason::MissingMainSnapshot => {
            "The automatic fix was rebased, but main’s comparison snapshot was unavailable. Review the fix before requesting the merge again."
        }
    };
    let files: Vec<_> = (0..count)
        .map(|index| format!("src/automatic_fix_{index}.rs"))
        .collect();
    boss_protocol::MergeRequestEnded::builder()
        .reason(reason)
        .files(files.clone())
        .approved_head(APPROVED)
        .repaired_head(FIXED)
        .detail(detail)
        .comparison(boss_protocol::MergeRepairComparison {
            approved_base: "1111111111111111111111111111111111111111".into(),
            repaired_base: "2222222222222222222222222222222222222222".into(),
            files: files
                .into_iter()
                .map(|file| boss_protocol::MergeRepairFileComparison {
                    file,
                    approved_patch: "No PR contribution in this file.".into(),
                    repaired_patch: "@@ -1 +1 @@\n-deny_request();\n+allow_request();".into(),
                })
                .collect(),
        })
        .build()
}

fn ending_review(note: boss_protocol::MergeRequestEnded) -> FixedDecisionReview {
    FixedDecisionReview::new(Decision::NeedsOwnerJudgement(OwnerJudgementEscalation {
        summary: "The automatic fix needs review before merging.".into(),
        reason: note.detail.clone(),
        detail: note.detail.clone(),
        review: None,
        ending: Some(Box::new(note)),
    }))
}

fn ending_card(f: &DeltaReviewScene) -> Task {
    match f.db.get_work_item(&f.candidate.work_item_id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        _ => panic!("expected card"),
    }
}

#[tokio::test]
async fn repair_return_to_ready_ends_without_questions_and_new_merge_approves_current_head() {
    for (_name, reason, count) in [
        ("single", boss_protocol::MergeRequestEndReason::OutsideScope, 1),
        ("multiple", boss_protocol::MergeRequestEndReason::OutsideScope, 4),
        (
            "reversed",
            boss_protocol::MergeRequestEndReason::ReversedOwnerDecision,
            1,
        ),
        (
            "missing-main",
            boss_protocol::MergeRequestEndReason::MissingMainSnapshot,
            0,
        ),
    ] {
        let f = DeltaReviewScene::new(APPROVED, FIXED);
        let note = ended_note(reason, count);
        let review = ending_review(note.clone());
        // Rollback restores the previous owner-question behavior.
        let before = DeltaReviewScene::new(APPROVED, FIXED);
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        settle_with_delta_options(
            &before.db,
            &before.candidate,
            &before.github,
            &review,
            Some(&dispatcher),
            SettleOptions {
                auto_review_bounce: true,
                repair_return_to_ready: false,
                delta_ai_review: true,
                keep_minor_review_fix: false,
                review_wakeup: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(before.open_decision_chores().len(), 1);

        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &review,
            Some(&dispatcher),
            SettleOptions {
                auto_review_bounce: true,
                repair_return_to_ready: true,
                delta_ai_review: true,
                keep_minor_review_fix: false,
                review_wakeup: false,
            },
        )
        .await
        .unwrap();
        assert!(f.standing().is_none());
        assert!(f.github.merges().is_empty());
        assert!(f.open_decision_chores().is_empty());
        let card = ending_card(&f);
        assert_eq!(card.review_section, Some(ReviewSection::Ready));
        assert!(card.operator_question.is_none());
        let intent = card.merge_intent.as_ref().unwrap();
        assert_eq!(intent.status, boss_protocol::MERGE_INTENT_NEEDS_REVIEW);
        assert_eq!(intent.reason.as_deref(), Some(note.reason.code()));
        let popover = card.merge_popover_status.unwrap();
        assert_eq!(
            popover.summary,
            note.summary()
                .replacen("Merge request ended:", "Merge: request ended —", 1)
        );
        assert!(!popover.detail.contains(&note.detail));
        assert_eq!(popover.details, vec![note.detail.clone()]);
        assert_eq!(
            popover.action.as_deref(),
            Some(boss_protocol::MERGE_POPOVER_ACTION_REQUEST_MERGE)
        );
        assert_eq!(popover.ended_request, Some(note));
        let renewed =
            f.db.record_merge_intent(&f.candidate.work_item_id, PR, Some(FIXED))
                .unwrap();
        assert_eq!(renewed.approved_head_sha.as_deref(), Some(FIXED));
        assert!(ending_card(&f).merge_popover_status.unwrap().ended_request.is_none());
    }
}

#[test]
fn repair_return_to_ready_migrates_questions_and_clears_note_on_head_change() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let intent = f.standing().unwrap();
    f.db.hold_merge_intent_for_owner_judgement(
        &intent.id,
        FIXED,
        "Automatic fix changed an out-of-scope file",
        "Changed `src/extra.rs` outside the PR scope",
        "Out-of-scope files: `src/extra.rs`",
        None,
    )
    .unwrap();
    let child = f.open_decision_chores().pop().unwrap();
    let (_, attention) =
        f.db.create_attention(
            boss_protocol::CreateAttentionInput::builder()
                .kind("question")
                .group_key("merge-repair-question")
                .source_task_id(&child.id)
                .association_task_id(&child.id)
                .source_kind("task_transcript")
                .question_type("yes_no")
                .prompt_text("Merge the repaired pull request?")
                .build(),
        )
        .unwrap();
    assert_eq!(f.db.migrate_merge_repair_questions().unwrap(), 1);
    assert_eq!(f.db.migrate_merge_repair_questions().unwrap(), 0);
    assert!(f.open_decision_chores().is_empty());
    assert!(f.standing().is_none());
    let card = ending_card(&f);
    assert_eq!(card.review_section, Some(ReviewSection::Ready));
    assert_eq!(
        card.merge_popover_status.unwrap().ended_request.unwrap().files,
        vec!["src/extra.rs"]
    );
    let WorkItem::Chore(retired) = f.db.get_work_item(&child.id).unwrap() else {
        panic!("decision chore");
    };
    assert_eq!(retired.status, TaskStatus::Archived);
    assert!(retired.operator_question.is_none());
    let attention_state: String =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT state FROM attention_groups WHERE id = ?1",
                [&attention.id],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(attention_state, "dismissed");
    let (claimed, pr, original) =
        f.db.claim_merge_ending_comparison(&f.candidate.work_item_id)
            .unwrap()
            .unwrap();
    assert_eq!(claimed, intent.id);
    assert_eq!(pr, PR);
    assert!(
        f.db.claim_merge_ending_comparison(&f.candidate.work_item_id)
            .unwrap()
            .is_none()
    );
    let comparison = ended_note(boss_protocol::MergeRequestEndReason::OutsideScope, 1)
        .comparison
        .unwrap();
    f.db.record_merge_ending_comparison(&claimed, &comparison).unwrap();
    let recovered = ending_card(&f).merge_popover_status.unwrap().ended_request.unwrap();
    assert_eq!(recovered.detail, original.detail);
    assert_eq!(recovered.comparison, Some(comparison.clone()));
    assert!(
        f.db.claim_merge_ending_comparison(&f.candidate.work_item_id)
            .unwrap()
            .is_none()
    );
    f.observe(REVISED, "success");
    f.db.record_merge_ending_comparison(&claimed, &comparison).unwrap();
    assert!(ending_card(&f).merge_intent.is_none());
    assert!(ending_card(&f).merge_popover_status.unwrap().ended_request.is_none());
    assert!(
        !f.db
            .end_merge_request_after_repair(
                &intent.id,
                &ended_note(boss_protocol::MergeRequestEndReason::OutsideScope, 1)
            )
            .unwrap()
    );
}

#[tokio::test]
async fn repair_return_to_ready_does_not_require_delta_ai_review() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let note = ended_note(boss_protocol::MergeRequestEndReason::OutsideScope, 1);
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &ending_review(note.clone()),
        None,
        SettleOptions {
            auto_review_bounce: true,
            repair_return_to_ready: true,
            delta_ai_review: false,
            keep_minor_review_fix: false,
            review_wakeup: false,
        },
    )
    .await
    .unwrap();
    assert!(f.standing().is_none());
    assert!(f.open_decision_chores().is_empty());
    assert!(f.github.merges().is_empty());
    assert_eq!(ending_card(&f).merge_popover_status.unwrap().ended_request, Some(note));
}

#[test]
fn repair_return_to_ready_legacy_reason_uses_the_explanation_not_path_fragments() {
    use boss_protocol::MergeRequestEndReason::{MissingMainSnapshot, OutsideScope, ReversedOwnerDecision};
    let legacy = |detail| boss_work_db::merge_request_ended::legacy_explanation(APPROVED, FIXED, detail);
    assert_eq!(
        legacy("Out-of-scope files: `src/domain/snapshot.rs`, `src/reversed_decisions.rs`").reason,
        OutsideScope
    );
    assert_eq!(legacy("An automatic fix appears to reverse an explicit owner decision recorded on this item: keep the retry bounded.").reason, ReversedOwnerDecision);
    assert_eq!(
        legacy("The rebased repair has no main snapshot available.").reason,
        MissingMainSnapshot
    );
    for old in [
        "Review before merging: The automatic fix was rebased, but main's comparison snapshot was unavailable",
        "Review before merging: An automatic fix has no main snapshot available.",
    ] {
        let note = legacy(old);
        assert_eq!(note.reason, MissingMainSnapshot);
        assert_eq!(
            note.detail,
            format!(
                "{}\n\nThe original merge request has ended.",
                boss_protocol::MISSING_MAIN_SNAPSHOT_DETAIL
            )
        );
    }
}

#[test]
fn repair_return_to_ready_migration_rolls_back_and_leaves_unrelated_questions_alone() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let intent = f.standing().unwrap();
    f.db.hold_merge_intent_for_owner_judgement(
        &intent.id,
        FIXED,
        "Automatic fix changed another file",
        "Changed `src/extra.rs` outside the PR scope",
        "Out-of-scope files: `src/extra.rs`",
        None,
    )
    .unwrap();
    f.db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_repair_ending BEFORE UPDATE OF status ON merge_intents
        WHEN NEW.status = 'needs_review' BEGIN SELECT RAISE(ABORT, 'injected ending failure'); END;",
        )
        .unwrap();
    assert!(
        f.db.migrate_merge_repair_questions()
            .unwrap_err()
            .to_string()
            .contains("injected ending failure")
    );
    assert!(f.standing().is_some());
    assert_eq!(f.open_decision_chores().len(), 1);
    let stored: i64 =
        f.db.connect()
            .unwrap()
            .query_row("SELECT count(*) FROM merge_request_endings", [], |row| row.get(0))
            .unwrap();
    assert_eq!(stored, 0);
    let other = DeltaReviewScene::new(APPROVED, FIXED);
    other
        .db
        .hold_merge_intent_for_owner_decision(
            &other.standing().unwrap().id,
            Some(FIXED),
            "The original approval is unavailable.",
            false,
        )
        .unwrap();
    assert_eq!(other.db.migrate_merge_repair_questions().unwrap(), 0);
    assert_eq!(other.open_decision_chores().len(), 1);
}

#[test]
fn repair_ending_disarms_submissions_and_rejects_stale_assessments() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let intent = f.standing().unwrap();
    let note = ended_note(boss_protocol::MergeRequestEndReason::OutsideScope, 1);
    f.observe(REVISED, "success");
    assert!(!f.db.end_merge_request_after_repair(&intent.id, &note).unwrap());
    assert_eq!(f.standing().unwrap().id, intent.id);
    f.observe(FIXED, "success");
    f.db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&f.candidate.work_item_id)
            .pr_url(PR)
            .head_sha(FIXED)
            .build(),
        "{}",
    )
    .unwrap();
    f.db.insert_trunk_merge_intent(
        boss_work_db::TrunkMergeIntentInsertInput::builder()
            .work_item_id(&f.candidate.work_item_id)
            .pr_url(PR)
            .pr_number(4652)
            .repo("acme/widget")
            .target_branch("main")
            .build(),
    )
    .unwrap();
    assert!(f.db.end_merge_request_after_repair(&intent.id, &note).unwrap());
    let status: String =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT status FROM github_merge_intents WHERE work_item_id = ?1 AND head_sha = ?2",
                rusqlite::params![f.candidate.work_item_id, FIXED],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(status, "disarm_pending");
    assert_eq!(
        f.db.get_active_trunk_merge_intent(&f.candidate.work_item_id)
            .unwrap()
            .unwrap()
            .last_trunk_state
            .as_deref(),
        Some(boss_work_db::TRUNK_INTENT_WITHDRAW)
    );
    assert!(ending_card(&f).merge_queue_state.is_none());
    let renewed =
        f.db.record_merge_intent(&f.candidate.work_item_id, PR, Some(FIXED))
            .unwrap();
    assert!(!f.db.end_merge_request_after_repair(&intent.id, &note).unwrap());
    assert_eq!(f.standing().unwrap().id, renewed.id);
}

#[test]
fn repair_return_to_ready_live_switch_stops_legacy_question_migration() {
    use boss_engine_merge_poller::SweepHost;
    let dir = tempfile::tempdir().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    f.db.hold_merge_intent_for_owner_judgement(
        &f.standing().unwrap().id,
        FIXED,
        "Automatic fix changed another file",
        "Review the unrelated change",
        "Out-of-scope files: `src/extra.rs`",
        None,
    )
    .unwrap();
    let host = crate::merge_poller_adapters::CoreSweepHost::with_remediation(None).with_feature_flags(flags.clone());
    flags
        .set(boss_feature_flags::MERGE_REPAIR_RETURN_TO_READY_FLAG, false)
        .unwrap();
    host.emit_merge_intent_audit(&f.db);
    assert!(f.standing().is_some());
    assert_eq!(f.open_decision_chores().len(), 1);
    flags
        .set(boss_feature_flags::MERGE_REPAIR_RETURN_TO_READY_FLAG, true)
        .unwrap();
    host.emit_merge_intent_audit(&f.db);
    assert!(f.standing().is_none());
    assert!(f.open_decision_chores().is_empty());
    flags
        .set(boss_feature_flags::MERGE_REPAIR_RETURN_TO_READY_FLAG, false)
        .unwrap();
    host.emit_merge_intent_audit(&f.db);
    assert!(f.standing().is_none());
}

struct FailingMainFetcher {
    repaired_head: String,
    recovered: std::sync::atomic::AtomicBool,
    calls: AtomicUsize,
    prerequisite_failure: std::sync::Mutex<Option<(Prerequisite, boss_engine_merge_intent_review::SourceError)>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Prerequisite {
    Metadata,
    Before,
    After,
}

impl FailingMainFetcher {
    fn fail_prerequisite(&self, which: Prerequisite) -> Result<(), boss_engine_merge_intent_review::SourceError> {
        if let Some((failing, error)) = self.prerequisite_failure.lock().unwrap().as_ref()
            && *failing == which
        {
            return Err(error.clone());
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl boss_engine_merge_intent_review::SourceFetcher for FailingMainFetcher {
    async fn metadata(
        &self,
        _pr_url: &str,
    ) -> Result<boss_github::pr_files::PrComparisonMetadata, boss_engine_merge_intent_review::SourceError> {
        self.fail_prerequisite(Prerequisite::Metadata)?;
        Ok(boss_github::pr_files::PrComparisonMetadata::builder()
            .number(4652)
            .title("Ship PR")
            .base_repository("acme/widget")
            .head_repository("acme/widget")
            .head_ref_name("feature")
            .base_sha("base-new")
            .head_sha(self.repaired_head.clone())
            .changed_files(1)
            .build())
    }

    async fn compare(
        &self,
        _repository: &str,
        base: &str,
        head: &str,
    ) -> Result<serde_json::Value, boss_engine_merge_intent_review::SourceError> {
        if head == self.repaired_head {
            self.fail_prerequisite(Prerequisite::After)?;
            Ok(serde_json::json!({
                "merge_base_commit": { "sha": "base-new" },
                "files": [{
                    "filename": "src/feature.rs",
                    "status": "modified",
                    "additions": 1,
                    "deletions": 1,
                    "changes": 2,
                    "patch": "@@ -30 +30 @@\n-old feature\n+new feature"
                }]
            }))
        } else if base == "base-new" {
            self.fail_prerequisite(Prerequisite::Before)?;
            Ok(serde_json::json!({
                "merge_base_commit": { "sha": "base-old" },
                "files": [{
                    "filename": "src/feature.rs",
                    "status": "modified",
                    "additions": 2,
                    "deletions": 2,
                    "changes": 4,
                    "patch": "@@ -1 +1 @@\n-a\n+b\n@@ -30 +30 @@\n-old feature\n+new feature"
                }]
            }))
        } else {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.recovered.load(Ordering::SeqCst) {
                return Ok(serde_json::json!({
                    "merge_base_commit": {"sha": "base-old"},
                    "files": (0..300).map(|index| serde_json::json!({"filename": format!("unrelated/{index}.txt")})).collect::<Vec<_>>()
                }));
            }
            Err(boss_engine_merge_intent_review::SourceError::Fetch(
                "503 Service Unavailable".into(),
            ))
        }
    }

    async fn compare_diff(
        &self,
        _: &str,
        base: &str,
        head: &str,
    ) -> Result<String, boss_engine_merge_intent_review::SourceError> {
        assert_eq!((base, head), ("base-old", "base-new"));
        let mut diff = String::new();
        for index in 0..431 {
            let path = if index == 430 {
                "src/feature.rs".into()
            } else {
                format!("unrelated/{index}.txt")
            };
            diff.push_str(&format!(
                "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-a\n+b\n"
            ));
        }
        Ok(diff)
    }
}

struct FetcherBackedRepairReview {
    inner: boss_engine_merge_intent_review::LiveRepairReview,
    fetcher: FailingMainFetcher,
}

#[async_trait::async_trait]
impl RepairReview for FetcherBackedRepairReview {
    fn main_snapshot_recovery_enabled(&self) -> bool {
        self.inner.main_snapshot_recovery_enabled()
    }

    fn workspace_snapshots_enabled(&self) -> bool {
        self.inner.workspace_snapshots_enabled()
    }
    async fn assess_for_ready(
        &self,
        pr_url: &str,
        approved: &str,
        repaired: &str,
        context: &RepairReviewContext,
    ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
        self.inner
            .assess_for_ready_with(&self.fetcher, pr_url, approved, repaired, context)
            .await
    }

    async fn assess(
        &self,
        pr_url: &str,
        approved: &str,
        repaired: &str,
    ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
        self.inner.assess_with(&self.fetcher, pr_url, approved, repaired).await
    }

    async fn assess_for_merge_intent(
        &self,
        pr_url: &str,
        approved: &str,
        repaired: &str,
        context: &RepairReviewContext,
    ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
        self.inner
            .assess_for_merge_intent_with(&self.fetcher, pr_url, approved, repaired, context)
            .await
    }
}

#[tokio::test]
async fn repair_return_to_ready_failed_main_fetch_ends_request_without_delta_or_question() {
    for delta_ai_review in [true, false] {
        let f = DeltaReviewScene::new(APPROVED, FIXED);
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        let review = FetcherBackedRepairReview {
            inner: boss_engine_merge_intent_review::LiveRepairReview::new()
                .with_workspace_snapshots_enabled(|| false)
                .with_main_snapshot_recovery_enabled(|| false)
                .with_lockfile_verification_enabled(|| false),
            fetcher: FailingMainFetcher {
                repaired_head: FIXED.into(),
                recovered: std::sync::atomic::AtomicBool::new(false),
                calls: AtomicUsize::new(0),
                prerequisite_failure: Default::default(),
            },
        };
        settle_with_delta_options(
            &f.db,
            &f.candidate,
            &f.github,
            &review,
            Some(&dispatcher),
            SettleOptions {
                auto_review_bounce: true,
                repair_return_to_ready: true,
                delta_ai_review,
                keep_minor_review_fix: false,
                review_wakeup: false,
            },
        )
        .await
        .unwrap();
        assert!(f.standing().is_none(), "request must end when main fetch fails");
        assert!(f.github.merges().is_empty(), "must never auto-merge");
        assert!(dispatcher.dispatched().is_empty(), "must not dispatch delta AI review");
        assert!(f.open_decision_chores().is_empty(), "must not raise an owner question");
        let ended = ending_card(&f).merge_popover_status.unwrap().ended_request.unwrap();
        assert_eq!(ended.reason, boss_protocol::MergeRequestEndReason::MissingMainSnapshot);
    }
}

#[test]
fn repair_ending_preserves_disarm_failure_in_popover_and_end_in_tx() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let intent = f.standing().unwrap();
    let note = ended_note(boss_protocol::MergeRequestEndReason::OutsideScope, 1);
    f.db.record_github_merge_intent(
        GithubMergeIntentInsertInput::builder()
            .work_item_id(&f.candidate.work_item_id)
            .pr_url(PR)
            .head_sha(FIXED)
            .build(),
        "{}",
    )
    .unwrap();
    assert!(f.db.end_merge_request_after_repair(&intent.id, &note).unwrap());
    assert!(
        f.db.record_merge_disarm_failure(&f.candidate.work_item_id, "gh pr merge --disable-auto failed")
            .unwrap()
    );
    let popover = ending_card(&f).merge_popover_status.unwrap();
    assert_eq!(popover.summary, "Merge: could not pause merging");
    assert_eq!(
        popover.action.as_deref(),
        Some(boss_protocol::MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST)
    );
    assert!(!popover.request_merge);
    assert!(popover.ended_request.is_none());

    // Pre-existing disarm_error is also preserved when end_in_tx clears merge_queue_detail.
    let f2 = DeltaReviewScene::new(APPROVED, FIXED);
    let intent2 = f2.standing().unwrap();
    f2.db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET merge_queue_state = 'queued',
                              merge_queue_detail = '{\"disarm_error\":\"still armed\",\"state\":\"queued\"}'
             WHERE id = ?1",
            [&f2.candidate.work_item_id],
        )
        .unwrap();
    assert!(f2.db.end_merge_request_after_repair(&intent2.id, &note).unwrap());
    let card2 = ending_card(&f2);
    assert!(card2.merge_queue_state.is_none());
    let detail: serde_json::Value = serde_json::from_str(card2.merge_queue_detail.as_deref().unwrap()).unwrap();
    assert_eq!(detail["disarm_error"].as_str(), Some("still armed"));
    assert!(detail.get("state").is_none());
    let popover2 = card2.merge_popover_status.unwrap();
    assert_eq!(popover2.summary, "Merge: could not pause merging");
    assert_eq!(
        popover2.action.as_deref(),
        Some(boss_protocol::MERGE_POPOVER_ACTION_OPEN_PULL_REQUEST)
    );
}

#[test]
fn repair_return_to_ready_migrates_stale_head_question_off_card() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let intent = f.standing().unwrap();
    f.db.hold_merge_intent_for_owner_judgement(
        &intent.id,
        FIXED,
        "Automatic fix changed an out-of-scope file",
        "Changed `src/extra.rs` outside the PR scope",
        "Out-of-scope files: `src/extra.rs`",
        None,
    )
    .unwrap();
    // Advance pr_head_sha directly so the legacy question is still active when
    // migration runs, exercising the stale-head `on_card = 0` guard in end_in_tx.
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
            rusqlite::params![f.candidate.work_item_id, REVISED],
        )
        .unwrap();
    assert_eq!(f.db.migrate_merge_repair_questions().unwrap(), 1);
    assert!(f.open_decision_chores().is_empty());
    assert!(f.standing().is_none());
    let on_card: i64 =
        f.db.connect()
            .unwrap()
            .query_row("SELECT on_card FROM merge_intents WHERE id = ?1", [&intent.id], |row| {
                row.get(0)
            })
            .unwrap();
    assert_eq!(on_card, 0);
    let card = ending_card(&f);
    assert!(card.merge_intent.is_none());
    assert!(card.merge_popover_status.unwrap().ended_request.is_none());
}

struct RecordingMergeExecutor {
    merges: Mutex<Vec<String>>,
}

impl RecordingMergeExecutor {
    fn new() -> Self {
        Self {
            merges: Mutex::new(Vec::new()),
        }
    }

    fn merges(&self) -> Vec<String> {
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
        let head = expected_head_sha.unwrap_or(APPROVED).to_owned();
        self.merges.lock().unwrap().push(head.clone());
        Ok(crate::merge_when_ready::DirectMergeSuccess { head_sha: head })
    }

    async fn disarm(&self, _pr_url: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn auto_merge_enabled(&self, _pr_url: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
}

struct FixedDecisionReview {
    decision: Decision,
    calls: AtomicUsize,
}

impl FixedDecisionReview {
    fn new(decision: Decision) -> Self {
        Self {
            decision,
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl RepairReview for FixedDecisionReview {
    async fn assess(
        &self,
        _pr_url: &str,
        _approved: &str,
        _repaired: &str,
    ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.decision.clone())
    }

    async fn assess_for_merge_intent(
        &self,
        _pr_url: &str,
        _approved: &str,
        _repaired: &str,
        _context: &RepairReviewContext,
    ) -> Result<Decision, boss_engine_merge_intent_review::TransientFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.decision.clone())
    }
}

struct DeltaReviewScene {
    db: WorkDb,
    candidate: PendingMergeCheck,
    github: RecordingMergeExecutor,
}

impl DeltaReviewScene {
    fn new(head_approved: &str, head_repaired: &str) -> Self {
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_test_product_named(&db, "Delta review merge");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE products SET merge_mechanism = 'direct' WHERE id = ?1",
                [&product.id],
            )
            .unwrap();
        let chore = db
            .create_chore(
                CreateChoreInput::builder()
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
                rusqlite::params![chore.id, head_approved],
            )
            .unwrap();

        db.record_github_merge_intent(
            GithubMergeIntentInsertInput::builder()
                .work_item_id(&chore.id)
                .pr_url(PR)
                .head_sha(head_approved)
                .build(),
            "{}",
        )
        .unwrap();
        db.record_merge_intent(&chore.id, PR, Some(head_approved)).unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 5 WHERE work_item_id = ?1",
                [&chore.id],
            )
            .unwrap();
        }
        db.retire_github_merge_intent(&chore.id, PR, "dequeued").unwrap();
        db.set_task_merge_queue_state(&chore.id, None, None).unwrap();

        let ci = db
            .insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&product.id)
                    .work_item_id(&chore.id)
                    .pr_url(PR)
                    .pr_number(4652)
                    .head_branch("fix")
                    .head_sha_at_trigger(head_approved)
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks("[\"test\"]")
                    .failure_kind("ci_failure")
                    .before_commit_sha(head_approved)
                    .build(),
            )
            .unwrap()
            .unwrap();
        db.mark_ci_remediation_succeeded(&ci.id, Some(head_repaired)).unwrap();

        let scene = Self {
            db,
            candidate: PendingMergeCheck {
                work_item_id: chore.id,
                product_id: product.id,
                pr_url: PR.to_owned(),
            },
            github: RecordingMergeExecutor::new(),
        };
        scene.probe_with_prior_review(head_repaired, "success");
        scene
    }

    fn complete_further_ci_repair(&self, before: &str, after: &str) {
        let repair = self
            .db
            .insert_ci_remediation(
                CiRemediationInsertInput::builder()
                    .product_id(&self.candidate.product_id)
                    .work_item_id(&self.candidate.work_item_id)
                    .pr_url(PR)
                    .pr_number(4652)
                    .head_branch("fix")
                    .head_sha_at_trigger(before)
                    .attempt_kind("fix")
                    .consumes_budget(1)
                    .failed_checks("[\"test\"]")
                    .failure_kind("ci_failure")
                    .before_commit_sha(before)
                    .build(),
            )
            .unwrap()
            .unwrap();
        self.db.mark_ci_remediation_succeeded(&repair.id, Some(after)).unwrap();
    }

    fn observe(&self, head_sha: &str, ci_state: &str) {
        self.db
            .update_task_pr_poll_state(
                &self.candidate.work_item_id,
                PrPollStateInput {
                    caller: "merge_intent_delta_review_test",
                    ci_required_state: ci_state,
                    review_required_state: "approved",
                    pr_mergeable_state: "mergeable",
                    pr_head_sha: Some(head_sha),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    fn probe_with_prior_review(&self, head_sha: &str, ci_state: &str) {
        self.observe(head_sha, ci_state);
        if ci_state == "success" {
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
    }

    fn standing(&self) -> Option<MergeIntent> {
        self.db
            .active_merge_intent(&self.candidate.work_item_id, &self.candidate.pr_url)
            .unwrap()
    }

    fn open_decision_chores(&self) -> Vec<Task> {
        let tree = self.db.get_work_tree(&self.candidate.product_id).unwrap();
        tree.chores
            .into_iter()
            .filter(|c| {
                crate::work::merge_intent_decision::is_merge_intent_decision_item(c)
                    && c.status == TaskStatus::Blocked
                    && c.blocked_reason.as_deref() == Some("awaiting_operator_answer")
            })
            .collect()
    }
}

fn flagged_structured_review() -> MergeRepairReview {
    MergeRepairReview {
        summary: "The CI fix changed retry handling in `src/lib.rs`.".into(),
        primary_concern: Some("Retry backoff changed from linear to exponential.".into()),
        items: vec![MergeRepairReviewItem {
            file: "src/lib.rs".into(),
            description: "Changed retry backoff calculation".into(),
        }],
        detail: "Changed retry backoff calculation in `src/lib.rs`.".into(),
    }
}

/// Complete a live pre-merge normal-pair batch on `target_sha` by submitting
/// real leaf `review_report` proposals, letting quorum dispatch the supervisor,
/// submitting the supervisor's `review_verdict`, marking executions completed,
/// and applying the verdict through the production verdict-apply path.
fn apply_batch_verdict(
    db: &WorkDb,
    root_id: &str,
    pr_url: &str,
    target_sha: &str,
    with_blocking_finding: bool,
) -> Option<String> {
    let batch_id: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM pr_review_batches
             WHERE cycle_root_id = ?1 AND phase = 'pre_merge' AND target_sha = ?2
             ORDER BY generation DESC, created_at DESC LIMIT 1",
            rusqlite::params![root_id, target_sha],
            |row| row.get(0),
        )
        .unwrap();
    let leaf_members: Vec<_> = db
        .review_batch_members(&batch_id)
        .unwrap()
        .into_iter()
        .filter(|m| {
            !matches!(
                m.role,
                ReviewBatchMemberRole::Supervisor | ReviewBatchMemberRole::PostMergeReviewer
            )
        })
        .collect();
    let leaf_findings = if with_blocking_finding {
        serde_json::json!([{
            "severity": "high",
            "category": "correctness",
            "confidence": "high",
            "file": "src/lib.rs",
            "location": "fn retry, ~L12",
            "title": "Off-by-one retry cap",
            "problem": "The CI fix retries one extra time on terminal errors.",
            "impact": "Retries after terminal failures.",
            "suggested_fix": "Stop retrying once max_attempts is reached.",
            "static_evidence": "Loop condition uses <= instead of <.",
            "needs_runtime_verification": false
        }])
    } else {
        serde_json::json!([])
    };
    let mut source_ids = Vec::new();
    for member in &leaf_members {
        let exec_id = member.execution_id.as_deref().unwrap();
        let prefix = match member.role {
            ReviewBatchMemberRole::ClaudeReviewer => "claude",
            ReviewBatchMemberRole::CodexReviewer => "codex",
            ReviewBatchMemberRole::AgyReviewer => "agy",
            ReviewBatchMemberRole::GrokReviewer => "grok",
            _ => unreachable!(),
        };
        if with_blocking_finding {
            source_ids.push(format!("{prefix}-1"));
        }
        let report_payload = boss_protocol::ReviewReportProposalPayload {
            batch_id: batch_id.clone(),
            target_sha: target_sha.to_owned(),
            report: serde_json::json!({
                "batch_id": batch_id,
                "pr_url": pr_url,
                "target_sha": target_sha,
                "phase": "pre_merge",
                "summary": if with_blocking_finding { "Found retry bug" } else { "Looks clean" },
                "coverage": {
                    "files_inspected": ["src/lib.rs"],
                    "files_omitted": [],
                    "limitations": []
                },
                "findings": leaf_findings
            }),
        };
        let submitted = db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: exec_id,
                work_item_id: root_id,
                kind: ProposalKind::ReviewReport,
                payload_json: &serde_json::to_string(&report_payload).unwrap(),
                idempotency_key: &format!("report-{exec_id}"),
            })
            .unwrap()
            .unwrap();
        assert_eq!(submitted.proposal.state, boss_protocol::ProposalState::Applied);
    }

    let sup_member = db
        .review_batch_members(&batch_id)
        .unwrap()
        .into_iter()
        .find(|m| m.role == ReviewBatchMemberRole::Supervisor)
        .expect("quorum must dispatch supervisor for normal reviewer pair");
    let sup_exec_id = sup_member.execution_id.as_deref().unwrap();

    let findings = if with_blocking_finding {
        serde_json::json!([{
            "id": "C1",
            "severity": "high",
            "category": "correctness",
            "confidence": "high",
            "file": "src/lib.rs",
            "location": "fn retry, ~L12",
            "title": "Off-by-one retry cap",
            "detail": "The CI fix retries one extra time on terminal errors. Stop retrying once max_attempts is reached.",
            "sources": source_ids
        }])
    } else {
        serde_json::json!([])
    };
    let payload = serde_json::json!({
        "batch_id": batch_id,
        "verdict": {
            "batch_id": batch_id,
            "pr_url": pr_url,
            "target_sha": target_sha,
            "phase": "pre_merge",
            "summary": if with_blocking_finding { "Found blocking retry bug" } else { "Delta looks clean" },
            "revision_warranted": with_blocking_finding,
            "findings": findings,
            "rejected": [],
            "contradictions": []
        }
    })
    .to_string();
    let proposal = db
        .submit_worker_proposal(SubmitWorkerProposalInput {
            execution_id: sup_exec_id,
            work_item_id: root_id,
            kind: ProposalKind::ReviewVerdict,
            payload_json: &payload,
            idempotency_key: &format!("verdict-{batch_id}"),
        })
        .unwrap()
        .unwrap()
        .proposal;
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed'
             WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)",
            [&batch_id],
        )
        .unwrap();
    }
    let observed_head = db.get_pr_status_snapshot(root_id).unwrap().unwrap().head_sha.unwrap();
    let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(&observed_head);
    let freshness = if observed_head == target_sha {
        crate::work::PreMergeTargetFreshness::Current
    } else {
        crate::work::PreMergeTargetFreshness::SupersededBy(observed_head)
    };
    let inputs = db.review_verdict_comparison(&proposal.id).unwrap();
    let head_observation_generation = db.pr_head_observation_generation(root_id).unwrap();
    let applied = db
        .apply_observed_review_verdict_proposal_reporting_with_options(
            &proposal.id,
            &checker,
            ReviewVerdictObservation {
                inputs,
                head_observation_generation,
                freshness: Some(freshness),
                deletions: Some(vec![]),
                severity_gate_bar: boss_pr_review::AlwaysOnCategoryBar::MediumOrAbove,
                post_merge_pr_metadata_followup_completion: true,
            },
            false,
        )
        .unwrap();
    let stored_proposal = db.worker_proposal(&proposal.id).unwrap().unwrap();
    assert_eq!(
        stored_proposal.state,
        boss_protocol::ProposalState::Applied,
        "verdict proposal must apply cleanly (changed_pr={:?})",
        applied.changed_pr
    );
    applied.remediation_id
}

#[tokio::test]
async fn flagged_automatic_fix_dispatches_normal_pair_delta_review_and_merges_when_clean() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let id = &f.candidate.work_item_id;
    let review = FixedDecisionReview::new(Decision::StructuredNeedsReview(flagged_structured_review()));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        keep_minor_review_fix: false,
        delta_ai_review: true,
        review_wakeup: false,
    };

    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();

    // 1. No owner question raised; merge intent stays active awaiting delta review.
    assert!(
        f.open_decision_chores().is_empty(),
        "must not ask owner on flagged diff"
    );
    assert!(f.github.merges().is_empty(), "must wait for AI review before merging");
    let standing = f.standing().expect("merge request must remain standing");
    assert_eq!(standing.status, MERGE_INTENT_ACTIVE);
    assert_eq!(
        standing.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
    );
    assert_eq!(standing.decided_head_sha.as_deref(), Some(FIXED));
    assert_eq!(dispatcher.dispatched(), vec![FIXED.to_owned()]);

    // 2. The dispatched batch uses the normal reviewer pair (not solo light) and
    //    delta review baseline points at APPROVED.
    let batch =
        f.db.review_batch_for_target(id, ReviewBatchPhase::PreMerge, FIXED)
            .unwrap()
            .expect("delta review batch must exist");
    assert!(!batch.single_reviewer, "must dispatch the normal reviewer pair");
    assert!(
        !batch.explicit,
        "background delta review must not become an explicit user launch"
    );
    let members = f.db.review_batch_members(&batch.id).unwrap();
    let leaf_count = members
        .iter()
        .filter(|m| {
            !matches!(
                m.role,
                ReviewBatchMemberRole::Supervisor | ReviewBatchMemberRole::PostMergeReviewer
            )
        })
        .count();
    assert!(leaf_count >= 2, "normal reviewer pair must have >= 2 leaf reviewers");
    assert_eq!(
        f.db.active_delta_review_approved_head(id, FIXED).unwrap().as_deref(),
        Some(APPROVED),
        "reviewer spawn must target the delta since approved_head_sha"
    );

    // 3. Clean AI review verdict re-approves FIXED and keeps the merge request standing.
    let revision_id = apply_batch_verdict(&f.db, id, PR, FIXED, false);
    assert!(revision_id.is_none());
    let reapproved = f
        .standing()
        .expect("merge request must remain standing after clean review");
    assert_eq!(reapproved.approved_head_sha.as_deref(), Some(FIXED));
    assert_eq!(reapproved.decided_head_sha.as_deref(), Some(FIXED));
    assert_eq!(reapproved.reason, None);

    // 4. Next clean probe proceeds to merge FIXED automatically.
    f.observe(FIXED, "success");
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    assert_eq!(f.github.merges(), vec![FIXED.to_owned()]);
    assert_eq!(
        review.calls.load(Ordering::SeqCst),
        1,
        "re-approved head skips diff check"
    );
}

#[tokio::test]
async fn delta_review_findings_create_revision_keep_merge_request_and_merge_after_fix() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let id = &f.candidate.work_item_id;
    let review = FixedDecisionReview::new(Decision::StructuredNeedsReview(flagged_structured_review()));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        keep_minor_review_fix: false,
        delta_ai_review: true,
        review_wakeup: false,
    };

    // 1. Flagged diff -> dispatches delta AI review.
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    assert!(f.open_decision_chores().is_empty());

    // 2. Delta review finds blocking issues -> creates normal findings revision
    //    AND keeps the merge request standing (even though keep_minor_review_fix is false).
    let revision_id =
        apply_batch_verdict(&f.db, id, PR, FIXED, true).expect("blocking findings must create a findings revision");
    let standing = f
        .standing()
        .expect("merge request must stay pending while findings revision runs");
    assert_eq!(standing.status, MERGE_INTENT_ACTIVE);
    assert_eq!(
        standing.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
    );

    // 3. Findings revision's auto-created execution finishes and pushes REVISED.
    {
        let conn = f.db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions
             SET status = 'completed', pr_head_after = ?2, finished_at = CAST(strftime('%s','now') AS TEXT)
             WHERE work_item_id = ?1",
            rusqlite::params![revision_id, REVISED],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision_id])
            .unwrap();
    }
    f.observe(REVISED, "success");

    // 4. Clean review on REVISED re-approves REVISED.
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    assert_eq!(dispatcher.dispatched(), vec![FIXED.to_owned(), REVISED.to_owned()]);
    let second_rev = apply_batch_verdict(&f.db, id, PR, REVISED, false);
    assert!(second_rev.is_none());
    let reapproved = f.standing().expect("merge request must remain standing");
    assert_eq!(reapproved.approved_head_sha.as_deref(), Some(REVISED));
    assert_eq!(reapproved.reason, None);

    // A later repair is compared as a repair, not against the cleared findings.
    assert_eq!(
        f.db.merge_intent_remediation(&reapproved).unwrap().review_fix_revisions,
        0
    );
    let later = "dddd4444dddd4444dddd4444dddd4444dddd4444";
    f.complete_further_ci_repair(REVISED, later);
    f.probe_with_prior_review(later, "success");
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    assert_eq!(
        f.standing().unwrap().reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
    );
    assert_eq!(dispatcher.dispatched().last().map(String::as_str), Some(later));
    apply_batch_verdict(&f.db, id, PR, later, false);

    // 5. Next clean probe with passing CI merges the latest reviewed repair automatically!
    f.observe(later, "success");
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    assert_eq!(f.github.merges(), vec![later.to_owned()]);
    assert!(f.open_decision_chores().is_empty());
}

#[tokio::test]
async fn flag_off_restores_todays_owner_confirmation_question() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let review = FixedDecisionReview::new(Decision::StructuredNeedsReview(flagged_structured_review()));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        keep_minor_review_fix: false,
        delta_ai_review: false,
        review_wakeup: false,
    };

    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();

    assert!(
        dispatcher.dispatched().is_empty(),
        "flag off must not dispatch delta review"
    );
    let standing = f.standing().expect("intent held awaiting owner decision");
    assert_eq!(
        standing.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    assert_eq!(f.open_decision_chores().len(), 1);
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn owner_judgement_escalation_asks_concrete_question_and_is_not_recovered() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let escalation = OwnerJudgementEscalation {
        ending: None,
        summary: "Automatic fix touched out-of-scope file `src/unrelated.rs` outside the approved PR.".into(),
        reason: "An automatic fix modified files outside the pull request's original scope beyond what conflict resolution requires: `src/unrelated.rs`. Confirm whether these out-of-scope edits belong in this pull request.".into(),
        detail: "Out-of-scope files: `src/unrelated.rs`".into(),
        review: None,
    };
    let review = FixedDecisionReview::new(Decision::NeedsOwnerJudgement(escalation));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        keep_minor_review_fix: false,
        delta_ai_review: true,
        review_wakeup: false,
    };

    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();

    assert!(
        dispatcher.dispatched().is_empty(),
        "owner judgement escalation must not dispatch delta review"
    );
    let standing = f.standing().expect("intent stays held for owner");
    assert_eq!(
        standing.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    let open = f.open_decision_chores();
    assert_eq!(open.len(), 1);
    assert!(
        open[0].description.contains("src/unrelated.rs"),
        "question must state concretely what changed and why it needs the owner: {}",
        open[0].description
    );
    assert!(
        !open[0]
            .description
            .contains("the diff check flagged changes to confirm before merging"),
        "must not fall back to generic diff-check boilerplate"
    );

    // Subsequent probes with flag ON must keep waiting for the owner (never recover away).
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    assert!(dispatcher.dispatched().is_empty());
    assert_eq!(f.open_decision_chores().len(), 1);
}

#[tokio::test]
async fn recovers_item_parked_on_legacy_diff_check_question_into_delta_review() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let review = FixedDecisionReview::new(Decision::StructuredNeedsReview(flagged_structured_review()));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");

    // 1. Simulate PR #4652: parked under the legacy behavior (flag OFF).
    settle_after_clean_probe_with_options(
        &f.db,
        &NoopExecutionPublisher,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        SettleOptions {
            auto_review_bounce: true,
            repair_return_to_ready: false,
            keep_minor_review_fix: false,
            delta_ai_review: false,
            review_wakeup: false,
        },
    )
    .await;
    assert_eq!(f.open_decision_chores().len(), 1);
    let stale_chore_id = f.open_decision_chores()[0].id.clone();
    assert_eq!(
        f.standing().unwrap().reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );

    // 2. Next evaluation with flag ON retires the stale question and dispatches delta review!
    settle_after_clean_probe_with_options(
        &f.db,
        &NoopExecutionPublisher,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        SettleOptions {
            auto_review_bounce: true,
            repair_return_to_ready: false,
            keep_minor_review_fix: false,
            delta_ai_review: true,
            review_wakeup: false,
        },
    )
    .await;

    assert!(
        f.open_decision_chores().is_empty(),
        "stale owner question must be retired"
    );
    let archived_chore = match f.db.get_work_item(&stale_chore_id).unwrap() {
        WorkItem::Chore(task) | WorkItem::Task(task) => task,
        other => panic!("unexpected work item: {other:?}"),
    };
    assert_eq!(archived_chore.status, TaskStatus::Archived);
    assert_eq!(
        f.standing().unwrap().reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
    );
    assert_eq!(dispatcher.dispatched(), vec![FIXED.to_owned()]);
    assert_eq!(
        review.calls.load(Ordering::SeqCst),
        2,
        "recovery must re-run the repair assessment rather than dispatching blindly"
    );
}

#[tokio::test]
async fn recovered_parked_item_still_runs_owner_judgement_checks() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let parked_review = FixedDecisionReview::new(Decision::StructuredNeedsReview(flagged_structured_review()));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_after_clean_probe_with_options(
        &f.db,
        &NoopExecutionPublisher,
        &f.candidate,
        &f.github,
        &parked_review,
        Some(&dispatcher),
        SettleOptions {
            auto_review_bounce: true,
            repair_return_to_ready: false,
            keep_minor_review_fix: false,
            delta_ai_review: false,
            review_wakeup: false,
        },
    )
    .await;
    assert_eq!(f.open_decision_chores().len(), 1);

    let judgement = FixedDecisionReview::new(Decision::NeedsOwnerJudgement(OwnerJudgementEscalation {
        ending: None,
        summary: "Repair changed src/unrelated.rs".into(),
        reason: "The repair changed an unrelated file; decide whether that change belongs here.".into(),
        detail: "src/unrelated.rs is outside the approved scope.".into(),
        review: None,
    }));
    settle_after_clean_probe_with_options(
        &f.db,
        &NoopExecutionPublisher,
        &f.candidate,
        &f.github,
        &judgement,
        Some(&dispatcher),
        SettleOptions {
            auto_review_bounce: true,
            repair_return_to_ready: false,
            keep_minor_review_fix: false,
            delta_ai_review: true,
            review_wakeup: false,
        },
    )
    .await;
    assert_eq!(judgement.calls.load(Ordering::SeqCst), 1);
    assert!(dispatcher.dispatched().is_empty());
    assert_eq!(f.open_decision_chores().len(), 1);
    assert_eq!(
        f.standing().unwrap().reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_OWNER_DECISION)
    );
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn core_sweep_host_honors_live_merge_intent_delta_ai_review_flag() {
    let dir = tempfile::tempdir().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    assert!(
        flags.is_enabled(MERGE_INTENT_DELTA_AI_REVIEW_FLAG),
        "merge_intent_delta_ai_review must default ON"
    );
    assert!(
        flags.is_enabled(boss_feature_flags::MERGE_BOUNCE_AUTO_REVIEW_FLAG),
        "merge_bounce_auto_review must default ON"
    );

    // Default ON: CoreSweepHost dispatches delta AI review instead of asking owner.
    let f_on = DeltaReviewScene::new(APPROVED, FIXED);
    let dispatcher_on = Arc::new(StubDeltaReviewDispatcher::new("base111"));
    let host_on = crate::merge_poller_adapters::CoreSweepHost::with_remediation(None)
        .with_merge_executor(Arc::new(RecordingMergeExecutor::new()))
        .with_merge_review(Arc::new(FixedDecisionReview::new(Decision::StructuredNeedsReview(
            flagged_structured_review(),
        ))))
        .with_delta_review_dispatcher(dispatcher_on.clone())
        .with_feature_flags(flags.clone());
    host_on
        .resume_merge_after_conflict(&f_on.db, &NoopExecutionPublisher, &f_on.candidate)
        .await;
    assert_eq!(dispatcher_on.dispatched(), vec![FIXED.to_owned()]);
    assert!(f_on.open_decision_chores().is_empty());

    // Toggled OFF live: CoreSweepHost restores today's owner confirmation question.
    flags.set(MERGE_INTENT_DELTA_AI_REVIEW_FLAG, false).unwrap();
    let f_off = DeltaReviewScene::new(APPROVED, FIXED);
    let dispatcher_off = Arc::new(StubDeltaReviewDispatcher::new("base111"));
    let host_off = crate::merge_poller_adapters::CoreSweepHost::with_remediation(None)
        .with_merge_executor(Arc::new(RecordingMergeExecutor::new()))
        .with_merge_review(Arc::new(FixedDecisionReview::new(Decision::StructuredNeedsReview(
            flagged_structured_review(),
        ))))
        .with_delta_review_dispatcher(dispatcher_off.clone())
        .with_feature_flags(flags);
    host_off
        .resume_merge_after_conflict(&f_off.db, &NoopExecutionPublisher, &f_off.candidate)
        .await;
    assert!(dispatcher_off.dispatched().is_empty());
    assert_eq!(f_off.open_decision_chores().len(), 1);
}

#[tokio::test]
async fn clean_unrelated_push_cannot_approve_or_submit_held_request() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let review = FixedDecisionReview::new(Decision::StructuredNeedsReview(flagged_structured_review()));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        keep_minor_review_fix: false,
        delta_ai_review: true,
        review_wakeup: false,
    };
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    f.observe(REVISED, "success");
    apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, FIXED, false);
    // An ordinary clean review of an unrelated push must not inherit the held authorization.
    dispatcher
        .dispatch_delta_review(&f.db, &f.candidate.work_item_id, PR, REVISED)
        .await
        .unwrap();
    apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, REVISED, false);
    let held = f.standing().unwrap();
    assert_eq!(held.approved_head_sha.as_deref(), Some(APPROVED));
    assert_eq!(held.decided_head_sha.as_deref(), Some(FIXED));
    assert!(!f.db.approve_merge_intent_after_delta_review(&held.id, REVISED).unwrap());
    assert!(
        f.db.get_active_github_merge_intent(&f.candidate.work_item_id, PR)
            .unwrap()
            .is_none()
    );
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    assert!(f.github.merges().is_empty());
    assert!(f.standing().is_none());
}

#[tokio::test]
async fn newer_repair_clean_verdict_still_requires_scope_assessment() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let review = FixedDecisionReview::new(Decision::StructuredNeedsReview(flagged_structured_review()));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        keep_minor_review_fix: false,
        delta_ai_review: true,
        review_wakeup: false,
    };
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    f.complete_further_ci_repair(FIXED, REVISED);
    f.observe(REVISED, "success");
    apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, FIXED, false);
    dispatcher
        .dispatch_delta_review(&f.db, &f.candidate.work_item_id, PR, REVISED)
        .await
        .unwrap();
    apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, REVISED, false);
    assert_eq!(f.standing().unwrap().approved_head_sha.as_deref(), Some(APPROVED));
    let judgement = FixedDecisionReview::new(Decision::NeedsOwnerJudgement(OwnerJudgementEscalation {
        ending: None,
        summary: "Repair changed src/unrelated.rs".into(),
        reason: "The repair changed an unrelated file; decide whether that change belongs here.".into(),
        detail: "src/unrelated.rs is outside the approved scope.".into(),
        review: None,
    }));
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &judgement, Some(&dispatcher), options)
        .await
        .unwrap();
    assert_eq!(judgement.calls.load(Ordering::SeqCst), 1);
    assert_eq!(f.open_decision_chores().len(), 1);
    assert!(f.github.merges().is_empty());
}

struct UnavailableDispatcher {
    calls: AtomicUsize,
    defer: bool,
}

#[async_trait::async_trait]
impl DeltaReviewDispatcher for UnavailableDispatcher {
    async fn dispatch_delta_review(
        &self,
        _: &WorkDb,
        _: &str,
        _: &str,
        _: &str,
    ) -> anyhow::Result<ReviewBatchDispatch> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.defer {
            Ok(ReviewBatchDispatch::AdmissionDeferred)
        } else {
            anyhow::bail!("PR metadata unavailable")
        }
    }
}

#[tokio::test]
async fn dispatch_errors_back_off_and_exhaust_without_owner_merge_question() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let review = FixedDecisionReview::new(Decision::NeedsReview("changed retry handling".into()));
    let dispatcher = UnavailableDispatcher {
        calls: AtomicUsize::new(0),
        defer: false,
    };
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        keep_minor_review_fix: false,
        delta_ai_review: true,
        review_wakeup: false,
    };
    for attempt in 1..=3 {
        settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
            .await
            .unwrap();
        assert_eq!(dispatcher.calls.load(Ordering::SeqCst), attempt);
        assert!(
            settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
                .await
                .unwrap()
                .is_none()
        );
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE merge_intent_review_attempts SET last_attempt = unixepoch() - 1000",
                [],
            )
            .unwrap();
    }
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    assert_eq!(dispatcher.calls.load(Ordering::SeqCst), 3);
    assert!(
        f.standing()
            .unwrap()
            .detail
            .unwrap()
            .contains("PR metadata unavailable")
    );
    assert!(f.open_decision_chores().is_empty());
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn admission_deferral_does_not_report_progress_or_spend_attempts() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let intent = f.standing().unwrap();
    f.db.hold_merge_intent_for_delta_review(&intent.id, FIXED).unwrap();
    let dispatcher = UnavailableDispatcher {
        calls: AtomicUsize::new(0),
        defer: true,
    };
    assert_eq!(
        continuation::dispatch_delta_review_for_head(&f.db, &f.standing().unwrap(), FIXED, &dispatcher, true)
            .await
            .unwrap(),
        continuation::Assessment::Unchanged
    );
    let attempts: i64 =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT attempts FROM merge_intent_review_attempts WHERE intent_id = ?1 AND head_sha = ?2",
                rusqlite::params![intent.id, FIXED],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(attempts, 0);
    assert!(f.open_decision_chores().is_empty());
}

#[tokio::test]
async fn failed_batch_pacing_obeys_review_wakeup_switch() {
    for review_wakeup in [true, false] {
        let f = DeltaReviewScene::new(APPROVED, FIXED);
        let review = FixedDecisionReview::new(Decision::NeedsReview("changed retry handling".into()));
        let dispatcher = StubDeltaReviewDispatcher::new("base111");
        let options = SettleOptions {
            delta_ai_review: true,
            review_wakeup,
            ..SettleOptions::default()
        };
        settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
            .await
            .unwrap();
        let conn = f.db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed' WHERE kind = 'pr_review'",
            [],
        )
        .unwrap();
        conn.execute("UPDATE pr_review_batches SET status = 'failed'", [])
            .unwrap();
        drop(conn);
        settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
            .await
            .unwrap();
        assert_eq!(dispatcher.dispatched().len(), if review_wakeup { 1 } else { 2 });
        if review_wakeup {
            f.db.connect()
                .unwrap()
                .execute(
                    "UPDATE merge_intent_review_attempts SET last_attempt = unixepoch() - 1000",
                    [],
                )
                .unwrap();
            settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
                .await
                .unwrap();
            assert_eq!(dispatcher.dispatched().len(), 2);
        }
        assert!(f.github.merges().is_empty());
    }
}

#[tokio::test]
async fn failed_batches_exhaust_as_operational_failure() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let review = FixedDecisionReview::new(Decision::NeedsReview("changed retry handling".into()));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        keep_minor_review_fix: false,
        delta_ai_review: true,
        review_wakeup: false,
    };
    for _ in 0..3 {
        settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
            .await
            .unwrap();
        let conn = f.db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed' WHERE kind = 'pr_review'",
            [],
        )
        .unwrap();
        conn.execute("UPDATE pr_review_batches SET status = 'failed'", [])
            .unwrap();
        conn.execute(
            "UPDATE merge_intent_review_attempts SET last_attempt = unixepoch() - 1000",
            [],
        )
        .unwrap();
    }
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    assert_eq!(dispatcher.dispatched().len(), 3);
    assert!(f.standing().unwrap().detail.unwrap().contains("failed after 3 batches"));
    assert!(f.open_decision_chores().is_empty());
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn ci_repair_between_findings_revision_and_clean_verdict_stays_on_delta_path() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let id = &f.candidate.work_item_id;
    let review = FixedDecisionReview::new(Decision::StructuredNeedsReview(flagged_structured_review()));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        keep_minor_review_fix: false,
        delta_ai_review: true,
        review_wakeup: false,
    };
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    let revision_id =
        apply_batch_verdict(&f.db, id, PR, FIXED, true).expect("blocking findings must create a findings revision");
    {
        let conn = f.db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions
             SET status = 'completed', pr_head_after = ?2, finished_at = CAST(strftime('%s','now') AS TEXT)
             WHERE work_item_id = ?1",
            rusqlite::params![revision_id, REVISED],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision_id])
            .unwrap();
    }
    let later = "dddd4444dddd4444dddd4444dddd4444dddd4444";
    f.complete_further_ci_repair(REVISED, later);
    f.probe_with_prior_review(later, "success");
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    let standing = f.standing().expect("merge request must stay active for the repair");
    assert_eq!(standing.status, MERGE_INTENT_ACTIVE);
    assert_eq!(
        standing.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
    );
    assert_eq!(dispatcher.dispatched().last().map(String::as_str), Some(later));
    assert!(f.github.merges().is_empty());
    apply_batch_verdict(&f.db, id, PR, later, false);
    f.observe(later, "success");
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    assert_eq!(f.github.merges(), vec![later.to_owned()]);
}

#[tokio::test]
async fn same_head_findings_wait_for_remediation_without_merge_question() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let review = FixedDecisionReview::new(Decision::NeedsReview("changed retry handling".into()));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        keep_minor_review_fix: false,
        delta_ai_review: true,
        review_wakeup: false,
    };
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    let revision = apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, FIXED, true).unwrap();
    // A completed revision which published no new head leaves the findings unresolved.
    let conn = f.db.connect().unwrap();
    conn.execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&revision])
        .unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed', pr_head_after = ?2 WHERE work_item_id = ?1",
        rusqlite::params![revision, FIXED],
    )
    .unwrap();
    drop(conn);
    f.observe(FIXED, "success");
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    let stalled = f.standing().unwrap();
    assert_eq!(
        stalled.reason.as_deref(),
        Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW)
    );
    assert!(
        stalled
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("found issues that were not addressed"),
        "unresolved same-head findings must surface attention: {:?}",
        stalled.detail
    );
    assert!(f.open_decision_chores().is_empty());
    assert!(f.github.merges().is_empty());
}

#[tokio::test]
async fn dropped_delta_findings_reapprove_without_a_new_head() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let review = FixedDecisionReview::new(Decision::NeedsReview("changed retry handling".into()));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    let options = SettleOptions {
        auto_review_bounce: true,
        repair_return_to_ready: false,
        keep_minor_review_fix: false,
        delta_ai_review: true,
        review_wakeup: false,
    };
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    let revision = apply_batch_verdict(&f.db, &f.candidate.work_item_id, PR, FIXED, true).unwrap();
    let conn = f.db.connect().unwrap();
    conn.execute(
        "UPDATE work_executions SET status = 'completed', pr_head_after = ?2 WHERE work_item_id = ?1",
        rusqlite::params![revision, FIXED],
    )
    .unwrap();
    conn.execute(
        "UPDATE tasks SET status = 'archived', archived_at = CAST(strftime('%s','now') AS TEXT) WHERE id = ?1",
        [&revision],
    )
    .unwrap();
    drop(conn);
    let held = f.standing().expect("request still standing after dropped findings");
    assert!(
        !f.db.merge_intent_repair_pending(&held).unwrap(),
        "dropped findings must not look like an in-flight repair"
    );
    f.observe(FIXED, "success");
    settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
        .await
        .unwrap();
    let standing = f.standing().expect("request stays active after dropped findings");
    assert_eq!(standing.approved_head_sha.as_deref(), Some(FIXED));
    assert_eq!(standing.reason, None);
    f.observe(FIXED, "success");
    crate::merge_when_ready::with_merge_transient_retry_enabled(false, async {
        settle_with_delta_options(&f.db, &f.candidate, &f.github, &review, Some(&dispatcher), options)
            .await
            .unwrap();
    })
    .await;
    assert_eq!(f.github.merges(), vec![FIXED.to_owned()]);
}

#[tokio::test]
async fn owner_judgement_uses_legacy_hold_when_delta_flag_is_off() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let review = FixedDecisionReview::new(Decision::NeedsOwnerJudgement(OwnerJudgementEscalation {
        ending: None,
        summary: "Repair changed an unrelated file".into(),
        reason: "The unrelated file needs an owner decision.".into(),
        detail: "Changed src/unrelated.rs".into(),
        review: None,
    }));
    let dispatcher = StubDeltaReviewDispatcher::new("base111");
    settle_with_delta_options(
        &f.db,
        &f.candidate,
        &f.github,
        &review,
        Some(&dispatcher),
        SettleOptions {
            auto_review_bounce: true,
            repair_return_to_ready: false,
            keep_minor_review_fix: false,
            delta_ai_review: false,
            review_wakeup: false,
        },
    )
    .await
    .unwrap();
    let held = f.standing().unwrap();
    assert!(
        f.db.is_merge_intent_recoverable_diff_check_hold(&held, Some(FIXED))
            .unwrap()
    );
    assert_eq!(f.open_decision_chores().len(), 1);
    assert!(dispatcher.dispatched().is_empty());
}

#[tokio::test]
async fn background_delta_admission_defers_for_capacity_and_live_work() {
    let f = DeltaReviewScene::new(APPROVED, FIXED);
    let mut dispatcher = StubDeltaReviewDispatcher::new("base111");
    // The pool has a minimum capacity of one reviewer pair; fill that reservation first.
    dispatcher.pool_size = 0;
    assert!(matches!(
        dispatcher
            .dispatch_delta_review(&f.db, &f.candidate.work_item_id, PR, FIXED)
            .await
            .unwrap(),
        ReviewBatchDispatch::Created { .. }
    ));
    let waiting =
        f.db.create_chore(
            CreateChoreInput::builder()
                .product_id(&f.candidate.product_id)
                .name("Waiting PR")
                .autostart(false)
                .build(),
        )
        .unwrap();
    f.db.update_work_item(
        &waiting.id,
        WorkItemPatch {
            pr_url: Some(PR.into()),
            status: Some("in_review".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(matches!(
        dispatcher
            .dispatch_delta_review(&f.db, &waiting.id, PR, FIXED)
            .await
            .unwrap(),
        ReviewBatchDispatch::AdmissionDeferred
    ));
    assert!(
        f.db.review_batch_for_target(&waiting.id, ReviewBatchPhase::PreMerge, FIXED)
            .unwrap()
            .is_none()
    );

    let g = DeltaReviewScene::new(APPROVED, FIXED);
    dispatcher.pool_size = 16;
    g.db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&g.candidate.work_item_id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();
    assert!(matches!(
        dispatcher
            .dispatch_delta_review(&g.db, &g.candidate.work_item_id, PR, FIXED)
            .await
            .unwrap(),
        ReviewBatchDispatch::AdmissionDeferred
    ));
    assert!(
        g.db.review_batch_for_target(&g.candidate.work_item_id, ReviewBatchPhase::PreMerge, FIXED)
            .unwrap()
            .is_none()
    );
}

#[path = "merge_intent_snapshot_tests.rs"]
mod snapshot_tests;

#[path = "merge_intent_bounce_tests.rs"]
mod bounce_tests;
