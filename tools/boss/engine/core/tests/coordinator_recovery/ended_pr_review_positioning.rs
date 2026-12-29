//! End-to-end review positioning and merge-poller behaviour when a pull request
//! merges or closes before, during, or after its `pr_review` workspace is
//! positioned, alongside real open-PR refusals and recovery of already-stuck
//! cards.

use std::sync::Mutex as StdMutex;

use boss_engine_runtime::dispatch_events::RecordingDispatchEventSink;
use boss_engine_runtime::merge_poller::tests::StubProbe;
use boss_engine_runtime::merge_poller::{PrLifecycleProbe, PrLifecycleState, run_one_pass};
use boss_engine_runtime::work::{PrInspect, PrOpenState, PrStateChecker, ReviewBatchCreateInput, ReviewBatchDispatch};
use boss_execution_contracts::ExecutionPublisher;
use boss_execution_contracts::test_doubles::{RecordingPublisher, RecordingPublisherWithFlag};
use boss_host_execution::cube::RefusedPrState;
use boss_observation_contracts::{CompletionRequests, PrReviewState, ReviewBatchEnqueuer, StopOutcome};
use boss_protocol::{
    CommentAnchor, CreateCommentInput, ReviewBatchPhase, ReviewBatchStatus, ReviewClassification, ReviewLanguageBucket,
    ReviewProfile, Task,
};

use super::helpers::*;

const PR_URL: &str = "https://github.com/spinyfin/mono/pull/5737";
const REPO_URL: &str = "https://github.com/spinyfin/mono.git";
const HEAD_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MERGE_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct DynamicPrChecker {
    state: StdMutex<PrOpenState>,
    head_sha: String,
}

impl DynamicPrChecker {
    fn new(initial: PrOpenState, head_sha: &str) -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(initial),
            head_sha: head_sha.to_owned(),
        })
    }

    fn set(&self, next: PrOpenState) {
        *self.state.lock().unwrap() = next;
    }
}

impl PrStateChecker for DynamicPrChecker {
    fn check(&self, _pr_url: &str) -> Result<PrOpenState> {
        Ok(self.state.lock().unwrap().clone())
    }

    fn inspect(&self, _pr_url: &str) -> Result<PrInspect> {
        Ok(PrInspect {
            open_state: self.state.lock().unwrap().clone(),
            head_sha: Some(self.head_sha.clone()),
            head_ref_name: Some("boss/exec_5737".to_owned()),
        })
    }
}

struct NoopEnqueuer;

#[async_trait]
impl ReviewBatchEnqueuer for NoopEnqueuer {
    async fn enqueue(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: usize) -> Result<ReviewBatchDispatch> {
        Ok(ReviewBatchDispatch::AdmissionDeferred)
    }
}

struct RecordingCompletionHandler {
    released: StdMutex<Vec<String>>,
    enqueuer: NoopEnqueuer,
}

impl RecordingCompletionHandler {
    fn new() -> Self {
        Self {
            released: StdMutex::new(Vec::new()),
            enqueuer: NoopEnqueuer,
        }
    }
}

#[async_trait]
impl CompletionRequests for RecordingCompletionHandler {
    fn pending_background_nudge_execution_ids(&self) -> Vec<String> {
        Vec::new()
    }
    async fn recheck_background_nudge(&self, _: &str) -> Option<StopOutcome> {
        None
    }
    fn review_pool_size(&self) -> usize {
        8
    }
    async fn force_release(&self, execution_id: &str) {
        self.released.lock().unwrap().push(execution_id.to_owned());
    }
    async fn record_parent_pr_merge_cancellation(&self, _: &WorkExecution, _: ExecutionStatus, _: &str) {}
    async fn force_stop_execution(&self, _: &str) {}
    async fn recheck_for_pr(&self, _: &str) -> StopOutcome {
        StopOutcome::AwaitingInput
    }
    async fn recheck_for_pr_late(&self, _: &boss_work_db::LatePrCandidate) -> StopOutcome {
        StopOutcome::AwaitingInput
    }
    fn reconcile_review_guide_source_from_probe(&self, _: &str, _: &str, _: &str, _: &str, _: i64) {}
    fn speculative_conflict_prediction_enabled(&self) -> bool {
        false
    }
    fn stacked_pr_auto_structuring_enabled(&self) -> bool {
        false
    }
    fn mechanical_rebase_enabled(&self) -> bool {
        false
    }
    fn review_batch_enqueuer(&self) -> &dyn ReviewBatchEnqueuer {
        &self.enqueuer
    }
}

fn task_row(db: &WorkDb, id: &str) -> Task {
    match db.get_work_item(id).unwrap() {
        WorkItem::Task(task) | WorkItem::Chore(task) => task,
        other => panic!("expected task/chore, got {other:?}"),
    }
}

fn open_db_with_checker(path: PathBuf, checker: Arc<dyn PrStateChecker>) -> Arc<WorkDb> {
    let db = boss_work_db::test_support::open_with_cached_schema(path)
        .unwrap()
        .with_pr_state_checker(checker);
    seed_local_claude_driver(&db);
    Arc::new(db)
}

/// Seed a chore whose implementation finished and opened `PR_URL`, currently
/// held `active` for its automated pre-merge review batch (`profile` selects
/// whether post-merge review rules apply).
fn seed_active_chore_with_pre_merge_review_batch(
    db: &WorkDb,
    profile: ReviewProfile,
) -> (String, String, String, WorkExecution) {
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("mono")
                .repo_remote_url(REPO_URL)
                .build(),
        )
        .unwrap();
    let chore = boss_work_db::test_support::create_test_chore_manual(db, product.id.clone(), "Raise NativeLink slots");
    let impl_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .repo_remote_url(REPO_URL)
                .build(),
        )
        .unwrap();
    let (_, run) = db
        .start_execution_run(
            &impl_exec.id,
            "worker-0",
            "repo-mono",
            "lease-impl",
            "ws-impl",
            "/ws/impl",
        )
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&impl_exec.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::Completed)
            .run_status("completed")
            .build(),
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'active', pr_url = ?2, pr_head_sha = ?3, repo_remote_url = ?4 WHERE id = ?1",
            rusqlite::params![chore.id, PR_URL, HEAD_SHA, REPO_URL],
        )
        .unwrap();
    let input = ReviewBatchCreateInput::builder()
        .cycle_root_id(chore.id.clone())
        .base_sha("base-sha")
        .classification(
            ReviewClassification::builder()
                .changed_files(vec!["tools/nativelink/config.json".to_owned()])
                .complexity_flags(vec![])
                .has_production_code(true)
                .metadata_missing(vec![])
                .production_languages(vec![ReviewLanguageBucket::Rust])
                .profile(profile)
                .subsystem_buckets(vec!["tools".to_owned()])
                .additions(40)
                .deletions(10)
                .build(),
        )
        .phase(ReviewBatchPhase::PreMerge)
        .pr_number(5737)
        .pr_url(PR_URL)
        .target_sha(HEAD_SHA)
        .single_reviewer_light(true)
        .build();
    let ReviewBatchDispatch::Created { batch, mut executions } =
        db.create_pre_merge_review_batch(input, REPO_URL).unwrap()
    else {
        panic!("expected pre-merge review batch creation");
    };
    assert_eq!(executions.len(), 1);
    (product.id, chore.id, batch.id, executions.remove(0))
}

fn seed_in_revision_comment(db: &WorkDb, chore_id: &str) -> String {
    let comment = db
        .create_comment(
            CreateCommentInput::builder()
                .artifact_kind("work_item")
                .artifact_id(chore_id)
                .doc_version("v0")
                .anchor(CommentAnchor {
                    exact: "slot count".to_owned(),
                    prefix: String::new(),
                    suffix: String::new(),
                })
                .body("Verify the slot cap")
                .author("human")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_comments SET status = 'in_revision', revise_task_id = ?2 WHERE id = ?1",
            rusqlite::params![comment.id, chore_id],
        )
        .unwrap();
    comment.id
}

fn comment_status(db: &WorkDb, comment_id: &str) -> String {
    db.connect()
        .unwrap()
        .query_row("SELECT status FROM work_comments WHERE id = ?1", [comment_id], |row| {
            row.get(0)
        })
        .unwrap()
}

fn merged_probe() -> Arc<StubProbe> {
    let probe = StubProbe::new();
    probe.set_probe(
        PR_URL,
        PrLifecycleProbe::builder()
            .url(PR_URL.to_owned())
            .state(PrLifecycleState::Merged)
            .maybe_base_ref_oid(Some("base-sha".to_owned()))
            .maybe_head_ref_oid(Some(HEAD_SHA.to_owned()))
            .maybe_merge_commit_oid(Some(MERGE_SHA.to_owned()))
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .build(),
    );
    probe
}

fn closed_unmerged_probe() -> Arc<StubProbe> {
    let probe = StubProbe::new();
    probe.set(PR_URL, PrLifecycleState::ClosedUnmerged);
    probe
}

fn make_test_coordinator(
    db: &Arc<WorkDb>,
    cube: Arc<FakeCubeClient>,
    events: Arc<RecordingDispatchEventSink>,
    publisher: Arc<dyn ExecutionPublisher>,
) -> Arc<ExecutionCoordinator> {
    Arc::new(
        ExecutionCoordinator::with_publisher(
            db.clone(),
            WorkerPool::new(1),
            cube,
            Arc::new(FakeExecutionRunner {
                pending: true,
                ..Default::default()
            }),
            publisher,
        )
        .with_dispatch_events(events),
    )
}

fn assert_no_open_attentions(db: &WorkDb, work_item_id: &str) {
    let open: Vec<_> = db
        .list_attention_items_for_work_item(work_item_id)
        .unwrap()
        .into_iter()
        .filter(|item| item.status == "open")
        .collect();
    assert!(open.is_empty(), "expected no open attention items, got {open:?}");
}

fn recovery_publisher() -> RecordingPublisherWithFlag {
    RecordingPublisher::with_enabled_flag("ended_pr_review_recovery")
}

fn abandon_reason_code(db: &WorkDb, execution_id: &str) -> Option<String> {
    db.connect()
        .unwrap()
        .query_row(
            "SELECT reason_code FROM task_status_audit
             WHERE execution_id = ?1 AND property = 'execution_abandoned'
             ORDER BY id DESC LIMIT 1",
            [execution_id],
            |row| row.get(0),
        )
        .ok()
}

// ── 1. Merge before, during, and after the review's workspace is positioned ─

#[tokio::test]
async fn pr_merged_before_review_positions_workspace_ends_review_quietly_and_finishes_card() {
    let dir = tempdir().unwrap();
    let checker = DynamicPrChecker::new(PrOpenState::Merged, HEAD_SHA);
    let db = open_db_with_checker(dir.path().join("boss.db"), checker);
    let (_product_id, chore_id, batch_id, review_exec) =
        seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Deep);

    // Claimed by the drain loop just before the merge poller records the merge.
    assert!(matches!(
        db.claim_execution_for_dispatch(&review_exec.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    let poller_publisher = recovery_publisher();
    let outcome = run_one_pass(&db, merged_probe().as_ref(), &poller_publisher, None, None, None).await;
    assert_eq!(outcome.merged, 1);

    let cube = Arc::new(FakeCubeClient::default());
    let events = Arc::new(RecordingDispatchEventSink::new());
    let publisher = Arc::new(recovery_publisher());
    let coordinator = make_test_coordinator(&db, cube.clone(), events.clone(), publisher);
    let worker = coordinator
        .pool_for_execution_for_test(&review_exec)
        .claim_worker(&review_exec.id, None)
        .await
        .unwrap();

    // The in-memory snapshot from the drain loop still attempts schedule_execution;
    // it retires before leasing or positioning a workspace.
    assert!(
        coordinator
            .schedule_execution_for_test(&review_exec, &worker, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    assert!(cube.lease_calls.lock().await.is_empty());
    assert!(cube.goto_calls.lock().await.is_empty());

    let card = task_row(&db, &chore_id);
    assert_eq!(card.status, TaskStatus::Done);
    assert!(card.blocked_reason.is_none());
    assert_no_open_attentions(&db, &chore_id);

    let retired_exec = db.get_execution(&review_exec.id).unwrap();
    assert_eq!(retired_exec.status, ExecutionStatus::Abandoned);
    assert_eq!(retired_exec.last_error.as_deref(), Some("parent PR merged"));
    assert_eq!(
        abandon_reason_code(&db, &review_exec.id).as_deref(),
        Some("review_batch_pr_ended")
    );
    assert_eq!(
        db.review_batch(&batch_id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
    let recorded_events = events.events_for(&review_exec.id).await;
    assert!(recorded_events.iter().all(|e| e.stage != "pre_start_failure"));
    assert!(recorded_events.iter().any(|e| e.stage == "execution_cancelled"));
    assert!(
        db.review_batch_for_target(&chore_id, ReviewBatchPhase::PostMerge, MERGE_SHA)
            .unwrap()
            .is_some(),
        "Deep PR must still receive its PostMerge review batch"
    );
}

#[tokio::test]
async fn pr_merged_during_review_workspace_positioning_ends_review_quietly_and_triggers_post_merge_review() {
    // Subcase A: the exact PR #5737 race — card is still `active` (poller has
    // not observed the merge yet) when `cube workspace goto --pr` sees MERGED.
    let dir = tempdir().unwrap();
    let checker = DynamicPrChecker::new(PrOpenState::Merged, HEAD_SHA);
    let db = open_db_with_checker(dir.path().join("boss.db"), checker);
    let (_product_id, chore_id, batch_id, review_exec) =
        seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Deep);

    let cube = Arc::new(FakeCubeClient {
        refused_pr_state: Some(RefusedPrState::Merged),
        ..Default::default()
    });
    let events = Arc::new(RecordingDispatchEventSink::new());
    let publisher = Arc::new(recovery_publisher());
    let coordinator = make_test_coordinator(&db, cube.clone(), events.clone(), publisher.clone());
    let worker = coordinator
        .pool_for_execution_for_test(&review_exec)
        .claim_worker(&review_exec.id, None)
        .await
        .unwrap();

    assert!(
        coordinator
            .schedule_execution_for_test(&review_exec, &worker, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    assert_eq!(cube.goto_calls.lock().await.len(), 1);
    assert_eq!(cube.release_calls.lock().await.len(), 1, "pre-start lease must release");

    // Card was NOT moved to blocked, and no attention item was opened.
    let before_poller = task_row(&db, &chore_id);
    assert_eq!(before_poller.status, TaskStatus::Active);
    assert!(before_poller.blocked_reason.is_none());
    assert!(before_poller.blocked_detail.is_none());
    assert_no_open_attentions(&db, &chore_id);
    assert!(
        publisher
            .pr_reconcile_requests
            .lock()
            .await
            .iter()
            .any(|url| url == PR_URL),
        "retiring a review for an ended PR must wake PR reconciliation"
    );

    let retired_exec = db.get_execution(&review_exec.id).unwrap();
    assert_eq!(retired_exec.status, ExecutionStatus::Abandoned);
    assert_eq!(retired_exec.last_error.as_deref(), Some("parent PR merged"));
    assert_eq!(
        abandon_reason_code(&db, &review_exec.id).as_deref(),
        Some("review_batch_pr_ended")
    );
    assert_eq!(
        db.review_batch(&batch_id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
    let recorded_events = events.events_for(&review_exec.id).await;
    assert!(
        recorded_events
            .iter()
            .all(|e| e.stage != "pre_start_failure" && e.stage != "cube_workspace_positioning_failed"),
        "quiet retirement must not record a pre-start failure: {recorded_events:?}"
    );
    assert!(recorded_events.iter().any(|e| e.stage == "execution_cancelled"));

    // Next merge-poller pass finishes the card to Done and spawns the PostMerge batch.
    let outcome = run_one_pass(&db, merged_probe().as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome.merged, 1);
    let done = task_row(&db, &chore_id);
    assert_eq!(done.status, TaskStatus::Done);
    assert!(done.blocked_reason.is_none());
    assert_no_open_attentions(&db, &chore_id);
    assert!(
        db.review_batch_for_target(&chore_id, ReviewBatchPhase::PostMerge, MERGE_SHA)
            .unwrap()
            .is_some(),
        "post-merge review path must handle the Deep PR after the pre-merge review ends quietly"
    );

    // Subcase B: `goto_workspace` positioned while the PR was still open, and
    // the PR merged right before `start_execution_run` (`check_review_batch_head_before_start`).
    let dir2 = tempdir().unwrap();
    let checker2 = DynamicPrChecker::new(PrOpenState::Open, HEAD_SHA);
    let db2 = open_db_with_checker(dir2.path().join("boss.db"), checker2.clone());
    let (_, chore_id2, _, review_exec2) = seed_active_chore_with_pre_merge_review_batch(&db2, ReviewProfile::Light);
    let checker_for_hook = checker2.clone();
    let cube2 = Arc::new(FakeCubeClient {
        on_goto: Some(Arc::new(move || checker_for_hook.set(PrOpenState::Merged))),
        ..Default::default()
    });
    let events2 = Arc::new(RecordingDispatchEventSink::new());
    let publisher2 = Arc::new(recovery_publisher());
    let coordinator2 = make_test_coordinator(&db2, cube2.clone(), events2.clone(), publisher2.clone());
    let worker2 = coordinator2
        .pool_for_execution_for_test(&review_exec2)
        .claim_worker(&review_exec2.id, None)
        .await
        .unwrap();
    assert!(
        coordinator2
            .schedule_execution_for_test(&review_exec2, &worker2, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    assert_eq!(cube2.release_calls.lock().await.len(), 1);
    assert_eq!(
        db2.get_execution(&review_exec2.id).unwrap().last_error.as_deref(),
        Some("parent PR merged")
    );
    assert_no_open_attentions(&db2, &chore_id2);
    let outcome2 = run_one_pass(&db2, merged_probe().as_ref(), publisher2.as_ref(), None, None, None).await;
    assert_eq!(outcome2.merged, 1);
    assert_eq!(task_row(&db2, &chore_id2).status, TaskStatus::Done);
}

#[tokio::test]
async fn pr_merged_after_review_workspace_is_positioned_finishes_card_and_retires_running_review() {
    let dir = tempdir().unwrap();
    let checker = DynamicPrChecker::new(PrOpenState::Open, HEAD_SHA);
    let db = open_db_with_checker(dir.path().join("boss.db"), checker.clone());
    let (_product_id, chore_id, batch_id, review_exec) =
        seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Deep);

    let cube = Arc::new(FakeCubeClient::default());
    let events = Arc::new(RecordingDispatchEventSink::new());
    let publisher = Arc::new(recovery_publisher());
    let coordinator = make_test_coordinator(&db, cube.clone(), events, publisher.clone());
    let worker = coordinator
        .pool_for_execution_for_test(&review_exec)
        .claim_worker(&review_exec.id, None)
        .await
        .unwrap();
    coordinator
        .schedule_execution_for_test(&review_exec, &worker, DispatchAdmission::Queued)
        .await
        .unwrap();
    assert_eq!(cube.goto_calls.lock().await.len(), 1);
    assert_eq!(
        db.get_execution(&review_exec.id).unwrap().status,
        ExecutionStatus::Running
    );

    // Now the PR merges while the reviewer is running.
    checker.set(PrOpenState::Merged);
    let handler = RecordingCompletionHandler::new();
    let outcome = run_one_pass(
        &db,
        merged_probe().as_ref(),
        publisher.as_ref(),
        None,
        Some(&handler),
        None,
    )
    .await;
    assert_eq!(outcome.merged, 1);

    let done = task_row(&db, &chore_id);
    assert_eq!(done.status, TaskStatus::Done);
    assert!(done.blocked_reason.is_none());
    assert_no_open_attentions(&db, &chore_id);

    let retired_exec = db.get_execution(&review_exec.id).unwrap();
    assert_eq!(retired_exec.status, ExecutionStatus::Abandoned);
    assert_eq!(retired_exec.last_error.as_deref(), Some("parent PR merged"));
    assert_eq!(
        abandon_reason_code(&db, &review_exec.id).as_deref(),
        Some("review_batch_pr_ended")
    );
    assert_eq!(
        db.review_batch(&batch_id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
    assert!(
        db.review_batch_for_target(&chore_id, ReviewBatchPhase::PostMerge, MERGE_SHA)
            .unwrap()
            .is_some(),
        "PostMerge review batch must still be created when PR merges while pre-merge review is running"
    );
}

// ── 2. Close without merge before, during, and after positioning ────────────

#[tokio::test]
async fn pr_closed_unmerged_before_review_positions_workspace_keeps_closed_unmerged_handling() {
    let dir = tempdir().unwrap();
    let checker = DynamicPrChecker::new(PrOpenState::ClosedUnmerged, HEAD_SHA);
    let db = open_db_with_checker(dir.path().join("boss.db"), checker);
    let (_product_id, chore_id, _batch_id, review_exec) =
        seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Deep);
    let comment_id = seed_in_revision_comment(&db, &chore_id);

    assert!(matches!(
        db.claim_execution_for_dispatch(&review_exec.id).unwrap(),
        DispatchClaimOutcome::Won
    ));
    let publisher = Arc::new(recovery_publisher());
    let outcome = run_one_pass(
        &db,
        closed_unmerged_probe().as_ref(),
        publisher.as_ref(),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(outcome.closed_unmerged, 1);
    assert_eq!(outcome.merged, 0);

    let cube = Arc::new(FakeCubeClient::default());
    let events = Arc::new(RecordingDispatchEventSink::new());
    let coordinator = make_test_coordinator(&db, cube.clone(), events, publisher);
    let worker = coordinator
        .pool_for_execution_for_test(&review_exec)
        .claim_worker(&review_exec.id, None)
        .await
        .unwrap();
    assert!(
        coordinator
            .schedule_execution_for_test(&review_exec, &worker, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    assert!(cube.goto_calls.lock().await.is_empty());

    let card = task_row(&db, &chore_id);
    assert_eq!(card.status, TaskStatus::Done);
    assert!(card.blocked_reason.is_none());
    assert_eq!(
        db.latest_status_audit_basis(&chore_id, "status").unwrap().as_deref(),
        Some("mark_chore_pr_closed_unmerged")
    );
    assert!(db.get_merge_evidence(&chore_id).unwrap().is_none());
    assert_eq!(
        comment_status(&db, &comment_id),
        "active",
        "in_revision comment must reopen"
    );
    assert_no_open_attentions(&db, &chore_id);
    assert_eq!(
        db.get_execution(&review_exec.id).unwrap().last_error.as_deref(),
        Some("PR closed unmerged")
    );
    assert!(
        db.review_batches_for_cycle_root(&chore_id)
            .unwrap()
            .iter()
            .all(|b| b.phase != ReviewBatchPhase::PostMerge),
        "closed-unmerged PR must never trigger a PostMerge review batch"
    );
}

#[tokio::test]
async fn pr_closed_unmerged_during_review_workspace_positioning_ends_review_quietly_and_keeps_closed_unmerged_handling()
{
    let dir = tempdir().unwrap();
    let checker = DynamicPrChecker::new(PrOpenState::ClosedUnmerged, HEAD_SHA);
    let db = open_db_with_checker(dir.path().join("boss.db"), checker);
    let (_product_id, chore_id, batch_id, review_exec) =
        seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Deep);
    let comment_id = seed_in_revision_comment(&db, &chore_id);

    let cube = Arc::new(FakeCubeClient {
        refused_pr_state: Some(RefusedPrState::Closed),
        ..Default::default()
    });
    let events = Arc::new(RecordingDispatchEventSink::new());
    let publisher = Arc::new(recovery_publisher());
    let coordinator = make_test_coordinator(&db, cube.clone(), events.clone(), publisher.clone());
    let worker = coordinator
        .pool_for_execution_for_test(&review_exec)
        .claim_worker(&review_exec.id, None)
        .await
        .unwrap();

    assert!(
        coordinator
            .schedule_execution_for_test(&review_exec, &worker, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    assert_eq!(cube.goto_calls.lock().await.len(), 1);
    assert_eq!(cube.release_calls.lock().await.len(), 1);

    // Card remains `active` (not blocked) with no attention items until the
    // merge poller applies the existing closed-unmerged transition.
    let before_poller = task_row(&db, &chore_id);
    assert_eq!(before_poller.status, TaskStatus::Active);
    assert!(before_poller.blocked_reason.is_none());
    assert_no_open_attentions(&db, &chore_id);
    let retired_exec = db.get_execution(&review_exec.id).unwrap();
    assert_eq!(retired_exec.status, ExecutionStatus::Abandoned);
    assert_eq!(retired_exec.last_error.as_deref(), Some("PR closed unmerged"));
    assert_eq!(
        db.review_batch(&batch_id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
    assert!(
        events
            .events_for(&review_exec.id)
            .await
            .iter()
            .all(|e| e.stage != "pre_start_failure")
    );

    let outcome = run_one_pass(
        &db,
        closed_unmerged_probe().as_ref(),
        publisher.as_ref(),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(outcome.closed_unmerged, 1);
    assert_eq!(outcome.merged, 0);
    let retired_card = task_row(&db, &chore_id);
    assert_eq!(retired_card.status, TaskStatus::Done);
    assert_eq!(
        db.latest_status_audit_basis(&chore_id, "status").unwrap().as_deref(),
        Some("mark_chore_pr_closed_unmerged")
    );
    assert!(db.get_merge_evidence(&chore_id).unwrap().is_none());
    assert_eq!(comment_status(&db, &comment_id), "active");
    assert_no_open_attentions(&db, &chore_id);

    // Also cover the post-`goto` / pre-`start_execution_run` window for ClosedUnmerged.
    let dir2 = tempdir().unwrap();
    let checker2 = DynamicPrChecker::new(PrOpenState::Open, HEAD_SHA);
    let db2 = open_db_with_checker(dir2.path().join("boss.db"), checker2.clone());
    let (_, chore_id2, _, review_exec2) = seed_active_chore_with_pre_merge_review_batch(&db2, ReviewProfile::Light);
    let checker_for_hook = checker2.clone();
    let cube2 = Arc::new(FakeCubeClient {
        on_goto: Some(Arc::new(move || checker_for_hook.set(PrOpenState::ClosedUnmerged))),
        ..Default::default()
    });
    let events2 = Arc::new(RecordingDispatchEventSink::new());
    let publisher2 = Arc::new(recovery_publisher());
    let coordinator2 = make_test_coordinator(&db2, cube2.clone(), events2, publisher2.clone());
    let worker2 = coordinator2
        .pool_for_execution_for_test(&review_exec2)
        .claim_worker(&review_exec2.id, None)
        .await
        .unwrap();
    assert!(
        coordinator2
            .schedule_execution_for_test(&review_exec2, &worker2, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    assert_eq!(
        db2.get_execution(&review_exec2.id).unwrap().last_error.as_deref(),
        Some("PR closed unmerged")
    );
    assert_no_open_attentions(&db2, &chore_id2);
    let outcome2 = run_one_pass(
        &db2,
        closed_unmerged_probe().as_ref(),
        publisher2.as_ref(),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(outcome2.closed_unmerged, 1);
    assert_eq!(task_row(&db2, &chore_id2).status, TaskStatus::Done);
}

#[tokio::test]
async fn pr_closed_unmerged_after_review_workspace_is_positioned_keeps_closed_unmerged_handling() {
    let dir = tempdir().unwrap();
    let checker = DynamicPrChecker::new(PrOpenState::Open, HEAD_SHA);
    let db = open_db_with_checker(dir.path().join("boss.db"), checker.clone());
    let (_product_id, chore_id, batch_id, review_exec) =
        seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Deep);
    let comment_id = seed_in_revision_comment(&db, &chore_id);

    let cube = Arc::new(FakeCubeClient::default());
    let events = Arc::new(RecordingDispatchEventSink::new());
    let publisher = Arc::new(recovery_publisher());
    let coordinator = make_test_coordinator(&db, cube.clone(), events, publisher.clone());
    let worker = coordinator
        .pool_for_execution_for_test(&review_exec)
        .claim_worker(&review_exec.id, None)
        .await
        .unwrap();
    coordinator
        .schedule_execution_for_test(&review_exec, &worker, DispatchAdmission::Queued)
        .await
        .unwrap();
    assert_eq!(
        db.get_execution(&review_exec.id).unwrap().status,
        ExecutionStatus::Running
    );

    checker.set(PrOpenState::ClosedUnmerged);
    let handler = RecordingCompletionHandler::new();
    let outcome = run_one_pass(
        &db,
        closed_unmerged_probe().as_ref(),
        publisher.as_ref(),
        None,
        Some(&handler),
        None,
    )
    .await;
    assert_eq!(outcome.closed_unmerged, 1);
    assert_eq!(outcome.merged, 0);

    let retired = task_row(&db, &chore_id);
    assert_eq!(retired.status, TaskStatus::Done);
    assert_eq!(
        db.latest_status_audit_basis(&chore_id, "status").unwrap().as_deref(),
        Some("mark_chore_pr_closed_unmerged")
    );
    assert!(db.get_merge_evidence(&chore_id).unwrap().is_none());
    assert_eq!(comment_status(&db, &comment_id), "active");
    assert_no_open_attentions(&db, &chore_id);

    let retired_exec = db.get_execution(&review_exec.id).unwrap();
    assert_eq!(retired_exec.status, ExecutionStatus::Abandoned);
    assert_eq!(retired_exec.last_error.as_deref(), Some("PR closed unmerged"));
    assert_eq!(
        db.review_batch(&batch_id).unwrap().unwrap().status,
        ReviewBatchStatus::Failed
    );
}

// ── 3. Real refusal on an open PR & recovery of an already stuck card ───────

#[tokio::test]
async fn real_positioning_refusal_on_open_pr_still_blocks_and_reports_then_finishes_if_later_merged() {
    let dir = tempdir().unwrap();
    let checker = DynamicPrChecker::new(PrOpenState::Open, HEAD_SHA);
    let db = open_db_with_checker(dir.path().join("boss.db"), checker.clone());
    let (_product_id, chore_id, _batch_id, review_exec) =
        seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Light);

    let cube = Arc::new(FakeCubeClient::default());
    cube.positioning_refused.store(true, Ordering::SeqCst);
    let events = Arc::new(RecordingDispatchEventSink::new());
    let publisher = Arc::new(recovery_publisher());
    let coordinator = make_test_coordinator(&db, cube, events.clone(), publisher.clone());
    let worker = coordinator
        .pool_for_execution_for_test(&review_exec)
        .claim_worker(&review_exec.id, None)
        .await
        .unwrap();

    assert!(
        coordinator
            .schedule_execution_for_test(&review_exec, &worker, DispatchAdmission::Queued)
            .await
            .is_err()
    );

    // Real open-PR refusal MUST block the card and open the attention item.
    let blocked = task_row(&db, &chore_id);
    assert_eq!(blocked.status, TaskStatus::Blocked);
    assert_eq!(blocked.blocked_reason.as_deref(), Some("workspace_positioning_refused"));
    assert!(
        blocked
            .blocked_detail
            .as_deref()
            .is_some_and(|detail| detail.contains("unpublished content"))
    );
    let open_attentions: Vec<_> = db
        .list_attention_items_for_work_item(&chore_id)
        .unwrap()
        .into_iter()
        .filter(|a| a.status == "open" && a.kind == "workspace_positioning_refused")
        .collect();
    assert_eq!(open_attentions.len(), 1);
    let recorded_events = events.events_for(&review_exec.id).await;
    let failure = recorded_events.iter().find(|e| e.stage == "pre_start_failure").unwrap();
    assert_eq!(failure.details["decision"], "blocked");
    assert_eq!(failure.details["reason"], "workspace_positioning_refused");

    // While the PR stays open on GitHub, merge-poller passes do NOT hide or clear the block.
    let open_probe = StubProbe::new();
    open_probe.set(
        PR_URL,
        PrLifecycleState::Open(boss_engine_runtime::merge_poller::OpenPrStatus::clean()),
    );
    let open_pass = run_one_pass(&db, open_probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(open_pass.total_transitions(), 0);
    assert_eq!(task_row(&db, &chore_id).status, TaskStatus::Blocked);
    assert_eq!(
        task_row(&db, &chore_id).blocked_reason.as_deref(),
        Some("workspace_positioning_refused")
    );

    // If that PR later merges anyway, the merge finishes the card and closes the
    // positioning-refusal attention, while preserving the genuine open-PR
    // `pr_review_quorum_failed` (`ClearedBy::HumanDecision`) record.
    checker.set(PrOpenState::Merged);
    let merged_pass = run_one_pass(&db, merged_probe().as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(merged_pass.merged, 1);
    let finished = task_row(&db, &chore_id);
    assert_eq!(finished.status, TaskStatus::Done);
    assert!(finished.blocked_reason.is_none());
    assert!(finished.blocked_detail.is_none());
    assert!(
        db.list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .into_iter()
            .all(|a| !(a.status == "open" && a.kind == "workspace_positioning_refused"))
    );
    let open_quorum: Vec<_> = db
        .list_attention_items_for_work_item(&chore_id)
        .unwrap()
        .into_iter()
        .filter(|a| a.status == "open" && a.kind == "pr_review_quorum_failed")
        .collect();
    assert_eq!(
        open_quorum.len(),
        1,
        "a genuine open-PR pr_review_quorum_failed item must stay open after merge: {open_quorum:?}"
    );
}

#[tokio::test]
async fn already_stuck_card_recovers_without_manual_repair_and_closes_attention() {
    let dir = tempdir().unwrap();
    let checker = DynamicPrChecker::new(PrOpenState::Merged, HEAD_SHA);
    let db = open_db_with_checker(dir.path().join("boss.db"), checker);
    let (_product_id, chore_id, _batch_id, review_exec) =
        seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Light);

    // Reproduce a card already stuck after `goto --pr` refused a merged PR
    // *before* the structured `refused_pr_state:` marker existed:
    // `record_workspace_positioning_refusal` moved the `active` card to
    // `blocked: workspace_positioning_refused` and opened the
    // `workspace_positioning_refused` attention item, while
    // `fail_review_batch_for_dispatch_failure` opened the ended-PR
    // `pr_review_quorum_failed` item with only cube's MERGED body text.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'claimed' WHERE id = ?1",
            [&review_exec.id],
        )
        .unwrap();
    let refusal_msg = "PR 5737 (spinyfin/mono) is MERGED — cannot position on a non-open PR.";
    let error_text = format!("Cube command failed: {refusal_msg}");
    db.record_workspace_positioning_refusal(&review_exec.id, "review-worker-25", None, &error_text, refusal_msg)
        .unwrap();
    db.fail_review_batch_for_dispatch_failure(&review_exec.id, "workspace_positioning_refused", &error_text)
        .unwrap();
    let stuck = task_row(&db, &chore_id);
    assert_eq!(stuck.status, TaskStatus::Blocked);
    assert_eq!(stuck.blocked_reason.as_deref(), Some("workspace_positioning_refused"));
    assert_eq!(db.list_positioning_holds().unwrap().len(), 1);
    assert_eq!(
        db.list_attention_items_for_work_item(&chore_id)
            .unwrap()
            .into_iter()
            .filter(|a| a.status == "open")
            .count(),
        2
    );

    // One merge-poller pass recovers the card to Done without manual intervention.
    let publisher = recovery_publisher();
    let outcome = run_one_pass(&db, merged_probe().as_ref(), &publisher, None, None, None).await;
    assert_eq!(outcome.merged, 1);

    let recovered = task_row(&db, &chore_id);
    assert_eq!(recovered.status, TaskStatus::Done);
    assert!(recovered.blocked_reason.is_none());
    assert!(recovered.blocked_detail.is_none());
    assert_no_open_attentions(&db, &chore_id);
    assert!(db.list_positioning_holds().unwrap().is_empty());
}

#[tokio::test]
async fn already_stuck_card_with_ended_pr_state_marker_closes_attention() {
    let dir = tempdir().unwrap();
    let checker = DynamicPrChecker::new(PrOpenState::Merged, HEAD_SHA);
    let db = open_db_with_checker(dir.path().join("boss.db"), checker);
    let (_product_id, chore_id, _batch_id, review_exec) =
        seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Light);

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'claimed' WHERE id = ?1",
            [&review_exec.id],
        )
        .unwrap();
    let refusal_msg = "PR 5737 (spinyfin/mono) is MERGED — cannot position on a non-open PR.";
    let error_text = format!("Cube command failed: {refusal_msg}");
    db.record_workspace_positioning_refusal(&review_exec.id, "review-worker-25", None, &error_text, refusal_msg)
        .unwrap();
    db.fail_review_batch_for_dispatch_failure_with_pr_state(
        &review_exec.id,
        "workspace_positioning_refused",
        &error_text,
        Some(PrOpenState::Merged),
    )
    .unwrap();
    assert_eq!(task_row(&db, &chore_id).status, TaskStatus::Blocked);

    let publisher = recovery_publisher();
    let outcome = run_one_pass(&db, merged_probe().as_ref(), &publisher, None, None, None).await;
    assert_eq!(outcome.merged, 1);
    assert_eq!(task_row(&db, &chore_id).status, TaskStatus::Done);
    assert_no_open_attentions(&db, &chore_id);
}

#[tokio::test]
async fn kill_switch_off_leaves_late_ended_pr_review_as_a_positioning_block() {
    let dir = tempdir().unwrap();
    let checker = DynamicPrChecker::new(PrOpenState::Merged, HEAD_SHA);
    let db = open_db_with_checker(dir.path().join("boss.db"), checker);
    let (_product_id, chore_id, _batch_id, review_exec) =
        seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Light);

    let cube = Arc::new(FakeCubeClient {
        refused_pr_state: Some(RefusedPrState::Merged),
        ..Default::default()
    });
    let events = Arc::new(RecordingDispatchEventSink::new());
    let publisher = Arc::new(RecordingPublisher::default());
    let coordinator = make_test_coordinator(&db, cube, events.clone(), publisher);
    let worker = coordinator
        .pool_for_execution_for_test(&review_exec)
        .claim_worker(&review_exec.id, None)
        .await
        .unwrap();

    assert!(
        coordinator
            .schedule_execution_for_test(&review_exec, &worker, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    let blocked = task_row(&db, &chore_id);
    assert_eq!(blocked.status, TaskStatus::Blocked);
    assert_eq!(blocked.blocked_reason.as_deref(), Some("workspace_positioning_refused"));
    let recorded_events = events.events_for(&review_exec.id).await;
    assert!(
        recorded_events.iter().any(|e| e.stage == "pre_start_failure"),
        "flag off must keep the pre-start failure path: {recorded_events:?}"
    );
}

#[tokio::test]
async fn kill_switch_off_does_not_probe_stuck_blocked_cards_and_open_pr_refusals_still_block() {
    let dir = tempdir().unwrap();
    let checker = DynamicPrChecker::new(PrOpenState::Merged, HEAD_SHA);
    let db = open_db_with_checker(dir.path().join("boss.db"), checker);
    let (_product_id, chore_id, _batch_id, review_exec) =
        seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Light);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'claimed' WHERE id = ?1",
            [&review_exec.id],
        )
        .unwrap();
    let refusal_msg = "PR 5737 (spinyfin/mono) is MERGED — cannot position on a non-open PR.";
    let error_text = format!("Cube command failed: {refusal_msg}");
    db.record_workspace_positioning_refusal(&review_exec.id, "review-worker-25", None, &error_text, refusal_msg)
        .unwrap();
    assert_eq!(task_row(&db, &chore_id).status, TaskStatus::Blocked);

    let outcome = run_one_pass(
        &db,
        merged_probe().as_ref(),
        &RecordingPublisher::default(),
        None,
        None,
        None,
    )
    .await;
    assert_eq!(outcome.total_transitions(), 0, "{outcome:?}");
    assert_eq!(task_row(&db, &chore_id).status, TaskStatus::Blocked);
    assert_eq!(
        task_row(&db, &chore_id).blocked_reason.as_deref(),
        Some("workspace_positioning_refused")
    );

    let dir_open = tempdir().unwrap();
    let open_checker = DynamicPrChecker::new(PrOpenState::Open, HEAD_SHA);
    let db_open = open_db_with_checker(dir_open.path().join("boss.db"), open_checker);
    let (_product_id, open_chore, _, open_review) =
        seed_active_chore_with_pre_merge_review_batch(&db_open, ReviewProfile::Light);
    let cube = Arc::new(FakeCubeClient::default());
    cube.positioning_refused.store(true, Ordering::SeqCst);
    let events = Arc::new(RecordingDispatchEventSink::new());
    let publisher = Arc::new(RecordingPublisher::default());
    let coordinator = make_test_coordinator(&db_open, cube, events, publisher);
    let worker = coordinator
        .pool_for_execution_for_test(&open_review)
        .claim_worker(&open_review.id, None)
        .await
        .unwrap();
    assert!(
        coordinator
            .schedule_execution_for_test(&open_review, &worker, DispatchAdmission::Queued)
            .await
            .is_err()
    );
    let blocked = task_row(&db_open, &open_chore);
    assert_eq!(blocked.status, TaskStatus::Blocked);
    assert_eq!(blocked.blocked_reason.as_deref(), Some("workspace_positioning_refused"));
}

#[tokio::test]
async fn kill_switch_off_still_retires_ended_pr_with_unchanged_head_after_positioning() {
    for (open_state, expected_reason) in [
        (PrOpenState::Merged, "parent PR merged"),
        (PrOpenState::ClosedUnmerged, "PR closed unmerged"),
    ] {
        let dir = tempdir().unwrap();
        let checker = DynamicPrChecker::new(PrOpenState::Open, HEAD_SHA);
        let db = open_db_with_checker(dir.path().join("boss.db"), checker.clone());
        let (_product_id, _chore_id, batch_id, review_exec) =
            seed_active_chore_with_pre_merge_review_batch(&db, ReviewProfile::Light);
        let checker_for_hook = checker.clone();
        let cube = Arc::new(FakeCubeClient {
            on_goto: Some(Arc::new(move || checker_for_hook.set(open_state.clone()))),
            ..Default::default()
        });
        let events = Arc::new(RecordingDispatchEventSink::new());
        let publisher = Arc::new(RecordingPublisher::default());
        let coordinator = make_test_coordinator(&db, cube.clone(), events.clone(), publisher);
        let worker = coordinator
            .pool_for_execution_for_test(&review_exec)
            .claim_worker(&review_exec.id, None)
            .await
            .unwrap();

        assert!(
            coordinator
                .schedule_execution_for_test(&review_exec, &worker, DispatchAdmission::Queued)
                .await
                .is_err()
        );
        assert_eq!(cube.goto_calls.lock().await.len(), 1);
        assert_eq!(cube.release_calls.lock().await.len(), 1);

        let retired_exec = db.get_execution(&review_exec.id).unwrap();
        assert_eq!(retired_exec.status, ExecutionStatus::Abandoned);
        assert_eq!(retired_exec.last_error.as_deref(), Some(expected_reason));
        assert_eq!(
            db.review_batch(&batch_id).unwrap().unwrap().status,
            ReviewBatchStatus::Failed
        );
        let recorded_events = events.events_for(&review_exec.id).await;
        assert!(
            recorded_events
                .iter()
                .any(|e| e.stage == "execution_cancelled" && e.details["stage"] == "pre_start_head_check"),
            "expected pre_start_head_check retirement event: {recorded_events:?}"
        );
        assert!(
            recorded_events.iter().all(|e| e.stage != "pane_spawned"),
            "reviewer pane must not be spawned on an ended PR: {recorded_events:?}"
        );
    }
}
