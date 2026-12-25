//! A run that ends at delivery while its PR's CI is still running: what the
//! opt-in changes, what stays released, and what waits for the checks.

use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use tempfile::tempdir;

use super::*;
use crate::ReviewBatchEnqueuer;
use crate::work::{CiContinuationState, ReviewBatchDispatch, WorkItem};
use boss_protocol::TaskStatus;

const PR: &str = "https://github.com/spinyfin/mono/pull/7100";
const HEAD: &str = "delivered-head";

/// Counts review admissions, admitting none.
#[derive(Default)]
struct CountAdmissions(AtomicUsize);

#[async_trait]
impl ReviewBatchEnqueuer for CountAdmissions {
    async fn enqueue(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: usize) -> anyhow::Result<ReviewBatchDispatch> {
        self.0.fetch_add(1, Ordering::SeqCst);
        anyhow::bail!("not admitted in this test")
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Delivery {
    _dirs: (TempDir, TempDir, TempDir),
    db: Arc<WorkDb>,
    chore_id: String,
    execution_id: String,
    flags: Arc<crate::feature_flags::FeatureFlagsStore>,
    handler: WorkerCompletionHandler,
    cube: Arc<StubCubeClient>,
    admissions: Arc<CountAdmissions>,
    captures: Arc<AtomicUsize>,
}

/// A live worker that has published [`HEAD`] to [`PR`].
async fn delivery(opted_in: bool, switch_on: bool) -> Delivery {
    let workspace = tempdir().unwrap();
    let (dir, db, _, chore_id, execution_id) = fixture(workspace.path());
    report_pr_created(&db, &execution_id, PR);
    if opted_in {
        db.opt_in_ci_continuation(&execution_id).unwrap();
    }
    let flags_dir = tempdir().unwrap();
    let flags = super::legacy_inference_flags(flags_dir.path());
    flags
        .set(boss_feature_flags::WORKER_CI_CONTINUATION_FLAG, switch_on)
        .unwrap();
    let execution = db.get_execution(&execution_id).unwrap();
    let verifier = StubBranchVerifier::ok(&crate::expected_branch_name(
        &execution_id,
        &execution.branch_naming,
        execution.worker_branch_prefix.as_deref(),
    ));
    verifier.set_head_oid(Ok(HEAD.to_owned())).await;
    *verifier.fresh_head_oid_result.lock().await = Ok(HEAD.to_owned());
    let admissions = Arc::new(CountAdmissions::default());
    let captures = Arc::new(AtomicUsize::new(0));
    let TestHarness { handler, cube, .. } = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let handler = handler
        .with_feature_flags(flags.clone())
        .with_branch_verifier(verifier)
        .with_merge_probe(Arc::new(FixedMergeabilityProbe {
            mergeability: boss_observation_contracts::OpenPrMergeability::Clean,
        }))
        .with_review_batch_enqueuer(admissions.clone())
        .with_source_packet_collector(counting_source_collector(
            captures.clone(),
            source_capture_packet(PR, "base", HEAD),
        ));
    Delivery::builder()
        .dirs((dir, flags_dir, workspace))
        .db(db)
        .chore_id(chore_id)
        .execution_id(execution_id)
        .flags(flags)
        .handler(handler)
        .cube(cube)
        .admissions(admissions)
        .captures(captures)
        .build()
}

impl Delivery {
    async fn declare_delivered(&self) {
        let outcome = self
            .handler
            .finalize_declared_run_done(&self.execution_id, boss_protocol::RunDoneOutcome::Delivered)
            .await;
        assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    }

    fn status(&self) -> TaskStatus {
        match self.db.get_work_item(&self.chore_id).unwrap() {
            WorkItem::Task(task) | WorkItem::Chore(task) => task.status,
            other => panic!("expected a task, got {other:?}"),
        }
    }

    fn hold(&self) -> Option<CiContinuationState> {
        self.db.ci_continuation(PR).unwrap().map(|row| row.state)
    }

    fn capture_guide_source(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.handler.reconcile_review_guide_source_for_execution(
            &self.execution_id,
            PR,
            crate::work::PrSourceCaptureTrigger::Completion,
        )
    }

    /// Background post-effects have had a chance to run.
    async fn settle(&self) {
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    }
}

#[tokio::test]
async fn an_opted_in_delivery_releases_the_run_and_holds_review_until_ci_passes() {
    let scene = delivery(true, true).await;

    scene.declare_delivered().await;
    scene.settle().await;

    let run = scene.db.get_execution(&scene.execution_id).unwrap();
    assert_eq!(run.status, ExecutionStatus::Completed);
    assert_eq!(run.pr_head_after.as_deref(), Some(HEAD));
    assert!(!scene.cube.release_calls.lock().await.is_empty());
    let row = scene.db.ci_continuation(PR).unwrap().unwrap();
    assert_eq!(
        (row.accepted_head.as_str(), row.execution_id.as_str()),
        (HEAD, scene.execution_id.as_str())
    );
    assert_eq!(scene.status(), TaskStatus::Active);
    assert_eq!(scene.admissions.0.load(Ordering::SeqCst), 0);
    assert!(scene.capture_guide_source().is_none());
    assert_eq!(scene.captures.load(Ordering::SeqCst), 0);

    // Stopping the instruction experiment after accepted delivery cannot drop
    // its durable continuation, even if a later launch revokes the opt-in.
    scene
        .flags
        .set(boss_feature_flags::FREE_WORKERS_DURING_CI_EXPERIMENT, false)
        .unwrap();
    scene.db.clear_ci_continuation_opt_in(&scene.execution_id).unwrap();
    assert!(scene.handler.ci_continuation_applies(&scene.execution_id, PR));
    // Turning the continuation switch off later must not drop the hold either.
    scene
        .flags
        .set(boss_feature_flags::WORKER_CI_CONTINUATION_FLAG, false)
        .unwrap();
    let row = scene.db.satisfy_ci_continuation(PR, HEAD).unwrap().unwrap();
    assert!(row.review_pending);
    scene.handler.release_ci_continuation(&row).await;

    assert!(scene.admissions.0.load(Ordering::SeqCst) > 0);
    assert_eq!(scene.hold(), Some(CiContinuationState::Released));
    assert!(scene.capture_guide_source().is_some());
}

#[tokio::test]
async fn an_opted_in_delivery_finalizes_when_draft_publication_is_off_and_no_draft_row_exists() {
    let scene = delivery(true, true).await;
    scene
        .flags
        .set(boss_feature_flags::WORKER_PR_DRAFT_PUBLICATION_FLAG, false)
        .unwrap();
    assert!(scene.db.draft_publication(PR).unwrap().is_none());

    scene.declare_delivered().await;
    scene.settle().await;

    let run = scene.db.get_execution(&scene.execution_id).unwrap();
    assert_eq!(run.status, ExecutionStatus::Completed);
    assert_eq!(run.pr_head_after.as_deref(), Some(HEAD));
    assert!(!scene.cube.release_calls.lock().await.is_empty());
    let row = scene.db.ci_continuation(PR).unwrap().unwrap();
    assert_eq!(
        (row.accepted_head.as_str(), row.execution_id.as_str()),
        (HEAD, scene.execution_id.as_str())
    );
    assert_eq!(scene.status(), TaskStatus::Active);
}

#[tokio::test]
async fn an_unchanged_run_and_a_switched_off_opt_in_take_no_hold() {
    for (opted_in, switch_on) in [(false, true), (true, false)] {
        let scene = delivery(opted_in, switch_on).await;

        scene.declare_delivered().await;
        scene.settle().await;

        assert_eq!(scene.hold(), None, "opted_in={opted_in} switch_on={switch_on}");
        assert!(scene.admissions.0.load(Ordering::SeqCst) > 0);
        assert!(!scene.cube.release_calls.lock().await.is_empty());
    }
}

fn insert_test_revision(db: &WorkDb, parent_id: &str, name: &str) -> String {
    let product_id = match db.get_work_item(parent_id).unwrap() {
        WorkItem::Task(t) | WorkItem::Chore(t) => t.product_id,
        other => panic!("unexpected item: {other:?}"),
    };
    let id = format!("task_rev_{name}");
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO tasks (id, product_id, parent_task_id, kind, name, status, priority, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'revision', ?4, 'active', 'medium', '1', '1')",
            rusqlite::params![id, product_id, parent_id, name],
        )
        .unwrap();
    id
}

#[tokio::test]
async fn a_revision_delivering_with_in_review_target_stays_active_and_skips_early_cascade() {
    let scene = delivery(true, true).await;
    let root_id = scene.chore_id.clone();
    let product_id = match scene.db.get_work_item(&root_id).unwrap() {
        WorkItem::Task(t) | WorkItem::Chore(t) => t.product_id,
        other => panic!("unexpected item: {other:?}"),
    };
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            [root_id.as_str(), PR],
        )
        .unwrap();
    let rev_id = insert_test_revision(&scene.db, &root_id, "c3");
    let comment_id = "cmt_c11".to_owned();
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO work_comments (id, artifact_kind, artifact_id, doc_version, anchor_json, body, author, status, revise_task_id, created_at, updated_at)
             VALUES (?1, 'pr_doc', 'art_c11', '1', '{}', 'fix this', 'human', 'in_revision', ?2, '1', '1')",
            rusqlite::params![comment_id, rev_id],
        )
        .unwrap();
    let dep_id = "task_dep_c3".to_owned();
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO tasks (id, product_id, kind, name, status, priority, created_at, updated_at)
             VALUES (?1, ?2, 'chore', 'dep', 'todo', 'medium', '1', '1')",
            rusqlite::params![dep_id, product_id],
        )
        .unwrap();
    let dep_exec = scene
        .db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(dep_id.clone())
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::WaitingDependency)
                .build(),
        )
        .unwrap();
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES (?1, ?2, 'blocks', '1')",
            rusqlite::params![dep_id, rev_id],
        )
        .unwrap();
    let rev_exec = scene
        .db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(rev_id.clone())
                .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();

    scene
        .db
        .record_worker_pr_completion_with_extras(
            &rev_exec.id,
            PR,
            WorkerPrCompletionTarget::InReview,
            crate::work::WorkerPrCompletionExtras::builder()
                .pr_head_after("rev-head")
                .ci_acceptance(crate::work::CiAcceptance {
                    head: "rev-head",
                    review_pending: false,
                })
                .build(),
        )
        .unwrap()
        .unwrap();

    let (WorkItem::Task(rev_after) | WorkItem::Chore(rev_after)) = scene.db.get_work_item(&rev_id).unwrap() else {
        panic!("expected revision task");
    };
    assert_eq!(rev_after.status, TaskStatus::Active);
    assert_eq!(scene.status(), TaskStatus::Active);
    assert_eq!(
        scene.db.get_execution(&dep_exec.id).unwrap().status,
        ExecutionStatus::WaitingDependency
    );
    assert_eq!(
        scene.db.get_comment(&comment_id).unwrap().unwrap().status,
        "in_revision"
    );

    // Finish the initial chore execution from `delivery()` so `has_writer` does not block release.
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [scene.execution_id.as_str()],
        )
        .unwrap();
    let released = scene.db.satisfy_ci_continuation(PR, "rev-head").unwrap().unwrap();
    assert_eq!(released.state, CiContinuationState::Released);
    let (WorkItem::Task(rev_released) | WorkItem::Chore(rev_released)) = scene.db.get_work_item(&rev_id).unwrap()
    else {
        panic!("expected revision task");
    };
    assert_eq!(rev_released.status, TaskStatus::InReview);
    assert_eq!(scene.status(), TaskStatus::InReview);
    assert_eq!(scene.db.get_comment(&comment_id).unwrap().unwrap().status, "resolved");
}

#[tokio::test]
async fn an_in_review_revision_inheriting_review_pending_gets_pr_url_for_release() {
    let scene = delivery(true, true).await;
    let root_id = scene.chore_id.clone();
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            [root_id.as_str(), PR],
        )
        .unwrap();
    // Root holds the PR with review_pending = true.
    scene.declare_delivered().await;
    scene.settle().await;
    let rev_id = insert_test_revision(&scene.db, &root_id, "c11_inherit");
    let rev_exec = scene
        .db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(rev_id.clone())
                .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();

    scene
        .db
        .record_worker_pr_completion_with_extras(
            &rev_exec.id,
            PR,
            WorkerPrCompletionTarget::InReview,
            crate::work::WorkerPrCompletionExtras::builder()
                .pr_head_after("rev-head-2")
                .build(),
        )
        .unwrap()
        .unwrap();

    let (WorkItem::Task(rev_after) | WorkItem::Chore(rev_after)) = scene.db.get_work_item(&rev_id).unwrap() else {
        panic!("expected revision task");
    };
    assert_eq!(rev_after.status, TaskStatus::Active);
    assert_eq!(rev_after.pr_url.as_deref(), Some(PR));
    let satisfied = scene.db.satisfy_ci_continuation(PR, "rev-head-2").unwrap().unwrap();
    assert_eq!(satisfied.state, CiContinuationState::Satisfied);
    assert!(scene.db.release_review_hold(&rev_id, None).unwrap());
    let (WorkItem::Task(rev_released) | WorkItem::Chore(rev_released)) = scene.db.get_work_item(&rev_id).unwrap()
    else {
        panic!("expected revision task");
    };
    assert_eq!(rev_released.status, TaskStatus::InReview);
}

#[tokio::test]
async fn a_skipped_revision_review_on_release_moves_the_root_card_to_in_review() {
    let scene = delivery(true, true).await;
    let root_id = scene.chore_id.clone();
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            [root_id.as_str(), PR],
        )
        .unwrap();
    let rev_id = insert_test_revision(&scene.db, &root_id, "c4");
    let rev_exec = scene
        .db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(rev_id.clone())
                .kind(boss_protocol::ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    // Finish the initial chore execution from `delivery()` so `has_writer` does not block release.
    scene
        .db
        .connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [scene.execution_id.as_str()],
        )
        .unwrap();
    // Mark the parent card parked so `maybe_enqueue_declared_delivery_reviewer` skips review and releases only `rev_id`.
    scene.db.park_work_item_as_actor(&root_id, true, None, "human").unwrap();
    scene
        .db
        .record_worker_pr_completion_with_extras(
            &rev_exec.id,
            PR,
            WorkerPrCompletionTarget::PendingReview,
            crate::work::WorkerPrCompletionExtras::builder()
                .pr_head_after("rev-head")
                .ci_acceptance(crate::work::CiAcceptance {
                    head: "rev-head",
                    review_pending: true,
                })
                .build(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(scene.status(), TaskStatus::Active);

    let row = scene.db.satisfy_ci_continuation(PR, "rev-head").unwrap().unwrap();
    scene.handler.release_ci_continuation(&row).await;

    let (WorkItem::Task(rev_after) | WorkItem::Chore(rev_after)) = scene.db.get_work_item(&rev_id).unwrap() else {
        panic!("expected revision task");
    };
    assert_eq!(rev_after.status, TaskStatus::InReview);
    assert_eq!(scene.status(), TaskStatus::InReview);
    assert_eq!(scene.hold(), Some(CiContinuationState::Released));
}
