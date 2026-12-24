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

    // Turning the switch off later must not drop what is already held.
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
