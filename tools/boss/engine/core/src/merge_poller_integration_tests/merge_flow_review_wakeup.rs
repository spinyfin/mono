//! End-to-end regression tests for waking waiting merge requests when a review
//! completes clean, is skipped, or ends without a verdict, without waiting for
//! another PR poll change or a periodic merge-poller sweep tick.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use boss_event_bus::EventBus;
use boss_feature_flags::{FeatureFlagsStore, MERGE_FLOW_REVIEW_WAKEUP_FLAG};
use boss_observation_contracts::{OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleState};
use boss_protocol::{
    CreateRevisionInput, MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW, MergeHeadBounceReason, ProposalKind, ProposalState,
    ReviewBatchMemberRole, ReviewBatchPhase,
};
use boss_work_db::{
    ConflictResolutionInsertInput, CreateExecutionInput, FakePrStateChecker, PrOpenState, PrPollStateInput,
    PreMergeTargetFreshness, REVIEW_GATE_OUTCOME_COMPLETED_CLEAN, REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
    ReviewBatchDispatch, ReviewVerdictInput, ReviewVerdictObservation, SubmitWorkerProposalInput,
    WorkerPrCompletionTarget,
};
use tempfile::tempdir;

use super::*;
use crate::merge_flow_test_stubs::{RecordingQueue, StubDeltaReviewDispatcher};

const APPROVED: &str = "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111";
const RESOLVED: &str = "b9f275e9b9f275e9b9f275e9b9f275e9b9f275e9";

#[derive(Default)]
struct EquivalentMainSnapshotReview {
    assessed: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl boss_engine_merge_intent_review::RepairReview for EquivalentMainSnapshotReview {
    async fn classify_head_change(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<MergeHeadBounceReason, boss_engine_merge_intent_review::TransientFailure> {
        Ok(MergeHeadBounceReason::ReviewedCommitsRewritten)
    }

    async fn assess(
        &self,
        _: &str,
        approved: &str,
        repaired: &str,
    ) -> Result<boss_engine_merge_intent_review::Decision, boss_engine_merge_intent_review::TransientFailure> {
        self.assessed
            .lock()
            .unwrap()
            .push((approved.to_owned(), repaired.to_owned()));
        Ok(boss_engine_merge_intent_review::Decision::Equivalent(
            "conflict rebase preserves approved changes against main".into(),
        ))
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ReviewWakeupFixture {
    db: Arc<WorkDb>,
    pr: String,
    id: String,
    queue: Arc<RecordingQueue>,
    review: Arc<EquivalentMainSnapshotReview>,
    delta_dispatcher: Arc<StubDeltaReviewDispatcher>,
    host: Arc<CoreSweepHost>,
    publisher: Arc<RecordingPublisher>,
    probe: Arc<StubProbe>,
    _flag_dir: tempfile::TempDir,
    flags: Arc<FeatureFlagsStore>,
    subscriber: tokio::task::JoinHandle<()>,
}

impl Drop for ReviewWakeupFixture {
    fn drop(&mut self) {
        self.subscriber.abort();
    }
}

impl ReviewWakeupFixture {
    async fn new(review_wakeup_enabled: bool) -> Self {
        static NEXT_PR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(7100);
        let number = NEXT_PR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pr = format!("https://github.com/eventbus/review-wakeup/pull/{number}");
        let bus = Arc::new(EventBus::new());
        let db = Arc::new(
            boss_work_db::test_support::open_with_cached_schema(":memory:".into())
                .unwrap()
                .with_event_bus(bus.clone()),
        );
        let (product_id, id) = make_chore_in_review(&db, "Review wakeup merge flow", &pr);

        // Initial standing merge intent approved at APPROVED, later repaired to
        // RESOLVED by a conflict resolution revision.
        db.record_merge_intent(&id, &pr, Some(APPROVED)).unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE merge_intents SET created_at = CAST(created_at AS INTEGER) - 600",
                [],
            )
            .unwrap();
        }
        // Record a clean verdict on the originally approved head so skip-with-
        // clean-baseline tests have a real clean baseline too.
        let initial_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&id)
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.record_worker_pr_completion(
            &initial_exec.id,
            &pr,
            Some(APPROVED),
            None,
            WorkerPrCompletionTarget::InReview,
            Some(ReviewVerdictInput {
                head_sha: Some(APPROVED.into()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            }),
        )
        .unwrap();

        // Simulate a completed conflict resolution that pushed RESOLVED, with
        // CI still in progress initially.
        let conflict = db
            .insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&product_id)
                    .work_item_id(&id)
                    .pr_url(&pr)
                    .pr_number(i64::from(number))
                    .head_branch("feat/review-wakeup")
                    .base_branch("main")
                    .head_sha_before(APPROVED)
                    .build(),
            )
            .unwrap()
            .expect("conflict resolution inserted");
        let revision = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&id)
                    .description("Resolve merge conflict")
                    .created_via(format!("merge-conflict:{}", conflict.id))
                    .build(),
                &FakePrStateChecker::always(PrOpenState::Open),
            )
            .unwrap();
        db.set_conflict_resolution_revision_task_id(&conflict.id, &revision.id)
            .unwrap();
        let rev_exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&revision.id)
                    .kind(ExecutionKind::RevisionImplementation)
                    .status(ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        db.record_worker_pr_completion(
            &rev_exec.id,
            &pr,
            Some(RESOLVED),
            None,
            WorkerPrCompletionTarget::InReview,
            None,
        )
        .unwrap();
        {
            let conn = db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions
                 SET pr_head_before = ?2, pr_head_after = ?3, pr_head_baseline_absorbed = 0
                 WHERE id = ?1",
                rusqlite::params![rev_exec.id, APPROVED, RESOLVED],
            )
            .unwrap();
            conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&revision.id])
                .unwrap();
        }
        db.mark_conflict_resolution_succeeded(&conflict.id, Some(RESOLVED))
            .unwrap();

        // Seed PR state: clean mergeability, head = RESOLVED, CI still in_progress.
        db.update_task_pr_poll_state(
            &id,
            PrPollStateInput {
                caller: "test_seed",
                ci_required_state: "in_progress",
                review_required_state: "approved",
                ci_required_detail: None,
                review_required_detail: None,
                merge_queue_state: None,
                merge_queue_detail: None,
                preserve_merge_queue_state: true,
                pr_mergeable_state: "mergeable",
                pr_merge_state_status: Some("CLEAN"),
                pr_head_sha: Some(RESOLVED),
                pr_updated_at: None,
            },
        )
        .unwrap();

        let flag_dir = tempdir().unwrap();
        let flags = Arc::new(FeatureFlagsStore::new(flag_dir.path().join("feature-flags.toml")));
        flags.set(MERGE_FLOW_REVIEW_WAKEUP_FLAG, review_wakeup_enabled).unwrap();

        let queue = Arc::new(RecordingQueue::default());
        let review = Arc::new(EquivalentMainSnapshotReview::default());
        let delta_dispatcher = Arc::new(StubDeltaReviewDispatcher::new("base111"));
        let host = Arc::new(
            core_host()
                .with_merge_executor(queue.clone())
                .with_merge_review(review.clone())
                .with_delta_review_dispatcher(delta_dispatcher.clone())
                .with_feature_flags(flags.clone()),
        );
        let publisher = Arc::new(RecordingPublisher::default());
        let probe = StubProbe::new();
        probe.set_with_base_head(
            &pr,
            PrLifecycleState::Open(OpenPrStatus {
                mergeability: OpenPrMergeability::Clean,
                ci: OpenPrCiStatus::Clean,
            }),
            "base111",
            RESOLVED,
        );
        let ready = Arc::new(tokio::sync::Notify::new());
        let subscriber = spawn_merge_flow_subscriber(
            MergeFlowSubscriberServices::builder()
                .work_db(db.clone())
                .probe(probe.clone())
                .publisher(publisher.clone())
                .host(host.clone())
                .event_bus(bus.clone())
                .feature_flags(flags.clone())
                .ready(ready.clone())
                .build(),
        );
        tokio::time::timeout(Duration::from_secs(5), ready.notified())
            .await
            .expect("subscriber ready");

        Self::builder()
            .db(db)
            .pr(pr)
            .id(id)
            .queue(queue)
            .review(review)
            .delta_dispatcher(delta_dispatcher)
            .host(host)
            .publisher(publisher)
            .probe(probe)
            .flag_dir(flag_dir)
            .flags(flags)
            .subscriber(subscriber)
            .build()
    }

    /// Admit an in-flight pre-merge review batch on RESOLVED.
    async fn start_review_batch(&self, head: &str) -> String {
        let metadata = serde_json::json!({
            "state": "OPEN",
            "baseRefOid": "base111",
            "headRefOid": head,
            "files": [{"path": "src/lib.rs"}],
            "additions": 10,
            "deletions": 2
        });
        let mut input =
            boss_engine_completion::review_batch_input_from_metadata(&self.db, &self.id, &self.pr, metadata).unwrap();
        input.single_reviewer_light = false;
        match self.db.request_delta_review_batch_for_pool(input, 16).unwrap() {
            ReviewBatchDispatch::Created { batch, .. } | ReviewBatchDispatch::ExistingBatch { batch, .. } => batch.id,
            other => panic!("expected review batch, got {other:?}"),
        }
    }

    /// Transition CI from in_progress -> success on RESOLVED (mirrors the
    /// `pr_flow` poll change that emits `MergeIntentReadyToSettle`).
    fn report_ci_green(&self, head: &str) {
        self.db
            .update_task_pr_poll_state(
                &self.id,
                PrPollStateInput {
                    caller: "test_ci_green",
                    ci_required_state: "success",
                    review_required_state: "approved",
                    ci_required_detail: None,
                    review_required_detail: None,
                    merge_queue_state: None,
                    merge_queue_detail: None,
                    preserve_merge_queue_state: true,
                    pr_mergeable_state: "mergeable",
                    pr_merge_state_status: Some("CLEAN"),
                    pr_head_sha: Some(head),
                    pr_updated_at: None,
                },
            )
            .unwrap();
    }

    /// Complete the review batch on `head` with a clean consolidated verdict.
    fn apply_clean_review_verdict(&self, batch_id: &str, head: &str) {
        let leaf_members: Vec<_> = self
            .db
            .review_batch_members(batch_id)
            .unwrap()
            .into_iter()
            .filter(|m| {
                !matches!(
                    m.role,
                    ReviewBatchMemberRole::Supervisor | ReviewBatchMemberRole::PostMergeReviewer
                )
            })
            .collect();
        for member in &leaf_members {
            let exec_id = member.execution_id.as_deref().unwrap();
            let report_payload = boss_protocol::ReviewReportProposalPayload {
                batch_id: batch_id.to_owned(),
                target_sha: head.to_owned(),
                report: serde_json::json!({
                    "batch_id": batch_id,
                    "pr_url": self.pr,
                    "target_sha": head,
                    "phase": "pre_merge",
                    "summary": "Looks clean",
                    "coverage": {
                        "files_inspected": ["src/lib.rs"],
                        "files_omitted": [],
                        "limitations": []
                    },
                    "findings": []
                }),
            };
            let submitted = self
                .db
                .submit_worker_proposal(SubmitWorkerProposalInput {
                    execution_id: exec_id,
                    work_item_id: &self.id,
                    kind: ProposalKind::ReviewReport,
                    payload_json: &serde_json::to_string(&report_payload).unwrap(),
                    idempotency_key: &format!("report-{exec_id}"),
                })
                .unwrap()
                .unwrap();
            assert_eq!(submitted.proposal.state, ProposalState::Applied);
        }

        let sup_member = self
            .db
            .review_batch_members(batch_id)
            .unwrap()
            .into_iter()
            .find(|m| m.role == ReviewBatchMemberRole::Supervisor)
            .expect("quorum must dispatch supervisor");
        let sup_exec_id = sup_member.execution_id.as_deref().unwrap();
        let payload = serde_json::json!({
            "batch_id": batch_id,
            "verdict": {
                "batch_id": batch_id,
                "pr_url": self.pr,
                "target_sha": head,
                "phase": "pre_merge",
                "summary": "Clean review on repaired head",
                "revision_warranted": false,
                "findings": [],
                "rejected": [],
                "contradictions": []
            }
        })
        .to_string();
        let proposal = self
            .db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: sup_exec_id,
                work_item_id: &self.id,
                kind: ProposalKind::ReviewVerdict,
                payload_json: &payload,
                idempotency_key: &format!("verdict-{batch_id}"),
            })
            .unwrap()
            .unwrap()
            .proposal;
        {
            let conn = self.db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'completed'
                 WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)",
                [batch_id],
            )
            .unwrap();
        }
        let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(head);
        let inputs = self.db.review_verdict_comparison(&proposal.id).unwrap();
        let head_observation_generation = self.db.pr_head_observation_generation(&self.id).unwrap();
        self.db
            .apply_observed_review_verdict_proposal_reporting_with_options(
                &proposal.id,
                &checker,
                ReviewVerdictObservation {
                    inputs,
                    head_observation_generation,
                    freshness: Some(PreMergeTargetFreshness::Current),
                    deletions: Some(vec![]),
                    severity_gate_bar: boss_pr_review::AlwaysOnCategoryBar::MediumOrAbove,
                    post_merge_pr_metadata_followup_completion: true,
                },
                false,
            )
            .unwrap();
    }

    /// Complete the review batch on `head` with a blocking findings verdict.
    /// Returns the minted findings-revision id.
    fn apply_findings_review_verdict(&self, batch_id: &str, head: &str) -> String {
        let leaf_members: Vec<_> = self
            .db
            .review_batch_members(batch_id)
            .unwrap()
            .into_iter()
            .filter(|m| {
                !matches!(
                    m.role,
                    ReviewBatchMemberRole::Supervisor | ReviewBatchMemberRole::PostMergeReviewer
                )
            })
            .collect();
        let leaf_findings = serde_json::json!([{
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
        }]);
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
            source_ids.push(format!("{prefix}-1"));
            let report_payload = boss_protocol::ReviewReportProposalPayload {
                batch_id: batch_id.to_owned(),
                target_sha: head.to_owned(),
                report: serde_json::json!({
                    "batch_id": batch_id,
                    "pr_url": self.pr,
                    "target_sha": head,
                    "phase": "pre_merge",
                    "summary": "Found retry bug",
                    "coverage": {
                        "files_inspected": ["src/lib.rs"],
                        "files_omitted": [],
                        "limitations": []
                    },
                    "findings": leaf_findings
                }),
            };
            let submitted = self
                .db
                .submit_worker_proposal(SubmitWorkerProposalInput {
                    execution_id: exec_id,
                    work_item_id: &self.id,
                    kind: ProposalKind::ReviewReport,
                    payload_json: &serde_json::to_string(&report_payload).unwrap(),
                    idempotency_key: &format!("report-{exec_id}"),
                })
                .unwrap()
                .unwrap();
            assert_eq!(submitted.proposal.state, ProposalState::Applied);
        }

        let sup_member = self
            .db
            .review_batch_members(batch_id)
            .unwrap()
            .into_iter()
            .find(|m| m.role == ReviewBatchMemberRole::Supervisor)
            .expect("quorum must dispatch supervisor");
        let sup_exec_id = sup_member.execution_id.as_deref().unwrap();
        let payload = serde_json::json!({
            "batch_id": batch_id,
            "verdict": {
                "batch_id": batch_id,
                "pr_url": self.pr,
                "target_sha": head,
                "phase": "pre_merge",
                "summary": "Found blocking retry bug",
                "revision_warranted": true,
                "findings": [{
                    "id": "C1",
                    "severity": "high",
                    "category": "correctness",
                    "confidence": "high",
                    "file": "src/lib.rs",
                    "location": "fn retry, ~L12",
                    "title": "Off-by-one retry cap",
                    "detail": "The CI fix retries one extra time on terminal errors. Stop retrying once max_attempts is reached.",
                    "sources": source_ids
                }],
                "rejected": [],
                "contradictions": []
            }
        })
        .to_string();
        let proposal = self
            .db
            .submit_worker_proposal(SubmitWorkerProposalInput {
                execution_id: sup_exec_id,
                work_item_id: &self.id,
                kind: ProposalKind::ReviewVerdict,
                payload_json: &payload,
                idempotency_key: &format!("verdict-{batch_id}"),
            })
            .unwrap()
            .unwrap()
            .proposal;
        {
            let conn = self.db.connect().unwrap();
            conn.execute(
                "UPDATE work_executions SET status = 'completed'
                 WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)",
                [batch_id],
            )
            .unwrap();
        }
        let checker = FakePrStateChecker::always(PrOpenState::Open).with_head_sha(head);
        let inputs = self.db.review_verdict_comparison(&proposal.id).unwrap();
        let head_observation_generation = self.db.pr_head_observation_generation(&self.id).unwrap();
        let applied = self
            .db
            .apply_observed_review_verdict_proposal_reporting_with_options(
                &proposal.id,
                &checker,
                ReviewVerdictObservation {
                    inputs,
                    head_observation_generation,
                    freshness: Some(PreMergeTargetFreshness::Current),
                    deletions: Some(vec![]),
                    severity_gate_bar: boss_pr_review::AlwaysOnCategoryBar::MediumOrAbove,
                },
                false,
            )
            .unwrap();
        applied
            .remediation_id
            .expect("blocking findings verdict must mint a findings revision")
    }

    fn has_merge_deferral(&self, reason: &str) -> bool {
        self.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM task_status_audit
                     WHERE work_item_id = ?1
                       AND property = 'merge_intent'
                       AND reason_code = ?2
                 )",
                rusqlite::params![self.id, reason],
                |row| row.get(0),
            )
            .unwrap()
    }

    async fn wait_until(&self, what: &str, pred: impl Fn(&Self) -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !pred(self) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }
}

/// Regression test reproducing the exact order of events:
/// 1. Active merge request waits while a review batch on the current head is
///    still running.
/// 2. CI goes green -> the intent re-checks immediately and defers on review
///    (either `waiting_for_review` or `awaiting_delta_review`).
/// 3. The review completes clean on the current head with NO further PR poll
///    changes and NO periodic sweep ticks.
/// 4. The merge request immediately wakes, verifies against the reviewed head,
///    and enqueues the PR.
#[tokio::test]
async fn ci_green_defers_on_review_then_clean_verdict_wakes_and_merges() {
    let f = ReviewWakeupFixture::new(true).await;
    let batch_id = f.start_review_batch(RESOLVED).await;

    // 1. CI goes green while the review batch on RESOLVED is still collecting.
    f.report_ci_green(RESOLVED);
    f.wait_until("intent defers on in-flight review after CI turns green", |f| {
        let waiting_delta =
            f.db.active_merge_intent(&f.id, &f.pr)
                .unwrap()
                .is_some_and(|i| i.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW));
        f.has_merge_deferral("waiting_for_review") || waiting_delta
    })
    .await;
    assert!(
        f.queue.submitted.lock().unwrap().is_empty(),
        "must not merge while review is still in flight"
    );

    // 2. Review completes clean on RESOLVED; PR state on GitHub does not change
    //    again and no periodic sweep runs.
    f.apply_clean_review_verdict(&batch_id, RESOLVED);

    // 3. The waiting merge request immediately wakes, runs repair review, and
    //    enqueues the reviewed head.
    f.wait_until("merge proceeds after clean review verdict", |f| {
        f.queue.submitted.lock().unwrap().as_slice() == [RESOLVED]
    })
    .await;
    assert_eq!(f.queue.submitted.lock().unwrap().as_slice(), [RESOLVED]);
    assert!(
        !f.review.assessed.lock().unwrap().is_empty(),
        "must run repair/main-snapshot assessment before enqueuing"
    );
    assert!(
        f.db.active_merge_intent(&f.id, &f.pr).unwrap().is_some(),
        "standing merge request remains active after enqueue"
    );
}

/// Exact `waiting_for_review` audit deferral when CI goes green while an
/// ordinary pre-merge review is still running, followed by the clean review
/// verdict waking the subscriber, running main-snapshot assessment, reusing
/// the completed full-pair review via `ContinueWithCompletedReview`, and
/// enqueuing the reviewed head in a single pass with zero sweep ticks.
#[tokio::test]
async fn waiting_for_review_audit_deferral_then_clean_verdict_wakes_and_merges() {
    let f = ReviewWakeupFixture::new(true).await;
    // Start with `merge_bounce_auto_review` off so CI turning green while the
    // review batch is still collecting defers directly with `waiting_for_review`.
    f.flags
        .set(boss_feature_flags::MERGE_BOUNCE_AUTO_REVIEW_FLAG, false)
        .unwrap();
    let batch_id = f.start_review_batch(RESOLVED).await;

    // 1. CI goes green -> intent re-checks immediately and records `waiting_for_review`.
    f.report_ci_green(RESOLVED);
    f.wait_until("waiting_for_review recorded when CI turns green", |f| {
        f.has_merge_deferral("waiting_for_review")
    })
    .await;
    assert!(f.queue.submitted.lock().unwrap().is_empty());

    // Re-enable `merge_bounce_auto_review` before the review completes so the
    // wakeup also verifies single-pass settlement when bounce sees an already-
    // completed full-pair review on the repaired head.
    f.flags
        .set(boss_feature_flags::MERGE_BOUNCE_AUTO_REVIEW_FLAG, true)
        .unwrap();

    // 2. The review finishes clean on RESOLVED (publishing MergeIntentWaitSatisfied).
    f.apply_clean_review_verdict(&batch_id, RESOLVED);

    // 3. Subscriber wakes immediately, runs main-snapshot assessment, sees the
    //    already-completed full pair review, and enqueues RESOLVED in one pass.
    f.wait_until("merge proceeds after review finishes clean", |f| {
        f.queue.submitted.lock().unwrap().as_slice() == [RESOLVED]
    })
    .await;
    assert_eq!(f.queue.submitted.lock().unwrap().as_slice(), [RESOLVED]);
    assert!(!f.review.assessed.lock().unwrap().is_empty());
}

/// When a review is skipped after CI goes green and the intent deferred on
/// `waiting_for_review`, the skip wakes the waiting merge request and the merge
/// proceeds without a sweep tick.
#[tokio::test]
async fn review_skipped_wakes_waiting_merge_request_and_merges() {
    let f = ReviewWakeupFixture::new(true).await;
    // Turn off auto-review bounce so a skipped pure-rebase review directly
    // satisfies Ready and settles via repair review + enqueue.
    let dir = tempdir().unwrap();
    let flags = Arc::new(FeatureFlagsStore::new(dir.path().join("flags.toml")));
    flags
        .set(boss_feature_flags::MERGE_BOUNCE_AUTO_REVIEW_FLAG, false)
        .unwrap();
    // Hold an open review execution so CI going green defers as `waiting_for_review`.
    let rev_exec =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&f.id)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let host = Arc::new(
        core_host()
            .with_merge_executor(f.queue.clone())
            .with_merge_review(f.review.clone())
            .with_delta_review_dispatcher(f.delta_dispatcher.clone())
            .with_feature_flags(flags.clone()),
    );
    f.subscriber.abort();
    let ready = Arc::new(tokio::sync::Notify::new());
    let sub = spawn_merge_flow_subscriber(
        MergeFlowSubscriberServices::builder()
            .work_db(f.db.clone())
            .probe(f.probe.clone())
            .publisher(f.publisher.clone())
            .host(host)
            .event_bus(f.db.event_bus().clone())
            .feature_flags(flags)
            .ready(ready.clone())
            .build(),
    );
    tokio::time::timeout(Duration::from_secs(5), ready.notified())
        .await
        .expect("subscriber ready");

    // 1. CI goes green -> defers on `waiting_for_review`.
    f.report_ci_green(RESOLVED);
    f.wait_until("waiting_for_review recorded before skip", |f| {
        f.has_merge_deferral("waiting_for_review")
    })
    .await;
    assert!(f.queue.submitted.lock().unwrap().is_empty());

    // 2. End the pending review execution and record a settled skip on RESOLVED
    //    carrying APPROVED's clean baseline.
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'cancelled', finished_at = unixepoch() WHERE id = ?1",
            [&rev_exec.id],
        )
        .unwrap();
    f.db.record_settled_review_skip(
        &rev_exec.id,
        &f.id,
        Some(RESOLVED),
        REVIEW_GATE_OUTCOME_SKIPPED_NOOP,
        Some(APPROVED),
        None,
    )
    .unwrap();

    // 3. The skip immediately wakes the waiting merge request and enqueues.
    f.wait_until("merge proceeds after review skip", |f| {
        f.queue.submitted.lock().unwrap().as_slice() == [RESOLVED]
    })
    .await;
    assert_eq!(f.queue.submitted.lock().unwrap().as_slice(), [RESOLVED]);
    sub.abort();
}

/// When a review batch ends without a verdict (insufficient quorum), the
/// waiting merge request wakes immediately and re-evaluates. A failed batch
/// is paced with the same attempt-scaled delay as a dispatch error, so the
/// replacement is not dispatched until that delay elapses.
#[tokio::test]
async fn review_ending_without_verdict_wakes_waiting_merge_request() {
    let f = ReviewWakeupFixture::new(true).await;
    let batch_id = f.start_review_batch(RESOLVED).await;

    // 1. CI goes green -> intent attaches the in-flight batch and waits as
    //    `awaiting_delta_review`.
    f.report_ci_green(RESOLVED);
    f.wait_until("intent holds awaiting_delta_review for in-flight batch", |f| {
        f.db.active_merge_intent(&f.id, &f.pr)
            .unwrap()
            .is_some_and(|i| i.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW))
    })
    .await;
    assert_eq!(f.delta_dispatcher.dispatched(), vec![RESOLVED]);

    // 2. Both leaves exhaust their retries without reporting, so the batch
    //    fails without a verdict (`fail_review_batch_with_attention`).
    {
        let conn = f.db.connect().unwrap();
        conn.execute(
            "UPDATE pr_review_batch_members
             SET status = 'failed', attempt = 2, terminal_at = unixepoch()
             WHERE batch_id = ?1",
            [&batch_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed', finished_at = unixepoch()
             WHERE id IN (SELECT execution_id FROM pr_review_batch_members WHERE batch_id = ?1)",
            [&batch_id],
        )
        .unwrap();
    }
    f.db.try_advance_review_batch_quorum(&batch_id).unwrap();

    // 3. The failure wakes the subscriber immediately, but redispatch is paced
    //    against the last attempt, so a replacement batch is not created yet.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        f.delta_dispatcher.dispatched(),
        vec![RESOLVED],
        "failed batch must not burn a replacement attempt before the backoff elapses"
    );
    assert!(
        f.db.active_merge_intent(&f.id, &f.pr).unwrap().is_some(),
        "merge request must stay active and keep progressing"
    );

    // 4. After the attempt-scaled delay, a sweep pass dispatches the replacement.
    let intent_id = f.db.active_merge_intent(&f.id, &f.pr).unwrap().unwrap().id;
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE merge_intent_review_attempts
             SET last_attempt = unixepoch() - 61
             WHERE intent_id = ?1 AND head_sha = ?2",
            rusqlite::params![intent_id, RESOLVED],
        )
        .unwrap();
    run_one_pass(
        f.db.as_ref(),
        f.probe.as_ref(),
        f.publisher.as_ref(),
        None,
        None,
        Some(f.host.as_ref()),
    )
    .await;
    f.wait_until("replacement delta review batch dispatched after backoff", |f| {
        f.delta_dispatcher.dispatched().len() >= 2
    })
    .await;
    let latest_batch =
        f.db.review_batch_for_target(&f.id, ReviewBatchPhase::PreMerge, RESOLVED)
            .unwrap()
            .expect("replacement batch created");
    assert_ne!(latest_batch.id, batch_id);
}

/// Dropping a pr_review findings revision (archive/delete) wakes the waiting
/// merge request through the merge-flow subscriber, without a hand-called
/// settle or a periodic sweep tick.
#[tokio::test]
async fn dropping_findings_revision_wakes_waiting_merge_request() {
    let f = ReviewWakeupFixture::new(true).await;
    let batch_id = f.start_review_batch(RESOLVED).await;

    f.report_ci_green(RESOLVED);
    f.wait_until("intent holds awaiting_delta_review for in-flight batch", |f| {
        f.db.active_merge_intent(&f.id, &f.pr)
            .unwrap()
            .is_some_and(|i| i.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW))
    })
    .await;

    let findings_revision = f.apply_findings_review_verdict(&batch_id, RESOLVED);
    f.wait_until("intent waits on the open findings revision", |f| {
        f.has_merge_deferral("waiting_for_review_findings_remediation")
            || f.db
                .active_merge_intent(&f.id, &f.pr)
                .unwrap()
                .is_some_and(|i| i.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW))
    })
    .await;
    assert!(
        f.queue.submitted.lock().unwrap().is_empty(),
        "open findings revision must keep the merge request from enqueueing"
    );

    f.db.delete_work_item(&findings_revision).unwrap();

    f.wait_until("merge proceeds after the findings revision is dropped", |f| {
        f.queue.submitted.lock().unwrap().as_slice() == [RESOLVED]
    })
    .await;
    assert_eq!(f.queue.submitted.lock().unwrap().as_slice(), [RESOLVED]);
}

/// With `merge_flow_review_wakeup` turned OFF, a clean review landing after CI
/// went green does NOT wake the waiting merge request until a periodic sweep
/// tick runs.
#[tokio::test]
async fn review_wakeup_flag_off_waits_for_sweep() {
    let f = ReviewWakeupFixture::new(false).await;
    let batch_id = f.start_review_batch(RESOLVED).await;

    // 1. CI goes green -> defers on review.
    f.report_ci_green(RESOLVED);
    f.wait_until("intent defers on review after CI turns green", |f| {
        let waiting_delta =
            f.db.active_merge_intent(&f.id, &f.pr)
                .unwrap()
                .is_some_and(|i| i.reason.as_deref() == Some(MERGE_INTENT_REASON_AWAITING_DELTA_REVIEW));
        f.has_merge_deferral("waiting_for_review") || waiting_delta
    })
    .await;

    // 2. Review completes clean, but with the kill switch OFF the subscriber
    //    does not wake on the review completion.
    f.apply_clean_review_verdict(&batch_id, RESOLVED);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        f.queue.submitted.lock().unwrap().is_empty(),
        "flag OFF must not enqueue without a sweep tick"
    );

    // 3. A periodic backstop sweep still settles. Same-pass continuation after
    //    an already-completed full-pair review is gated off, so hold and
    //    enqueue can take two passes.
    run_one_pass(
        f.db.as_ref(),
        f.probe.as_ref(),
        f.publisher.as_ref(),
        None,
        None,
        Some(f.host.as_ref()),
    )
    .await;
    run_one_pass(
        f.db.as_ref(),
        f.probe.as_ref(),
        f.publisher.as_ref(),
        None,
        None,
        Some(f.host.as_ref()),
    )
    .await;
    assert_eq!(f.queue.submitted.lock().unwrap().as_slice(), [RESOLVED]);
}
