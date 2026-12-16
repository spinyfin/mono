//! A published PR must not turn a worker's declared wait into completion.
use super::*;

const PR: &str = "https://github.com/spinyfin/mono/pull/826";
const FLAG: &str = "completion_respects_declared_wait";

fn staged_harness(db: Arc<WorkDb>, execution_id: &str) -> TestHarness {
    let mut harness = TestHarness::new(db.clone(), StubPrDetector::ok(None));
    let staged = Arc::new(crate::pr_url_capture::StagedPrUrlCache::new());
    staged.record_if_unset(execution_id, PR);
    harness.handler = harness
        .handler
        .with_staged_pr_urls(staged)
        .with_wait_registry(Arc::new(crate::wait_registry::WaitRegistry::with_work_db(db)));
    harness
}

fn declare_wait(handler: &WorkerCompletionHandler, execution_id: &str, duration: u64, now: i64) {
    handler
        .wait_registry
        .declare(execution_id, "waiting for CI".into(), None, duration, now)
        .unwrap();
}

#[tokio::test]
async fn staged_revision_wait_survives_stop_and_periodic_recheck_until_expiry() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, revision, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let harness = staged_harness(db.clone(), &execution_id);
    assert!(harness.handler.feature_flags.is_enabled(FLAG));
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    declare_wait(&harness.handler, &execution_id, 1800, now);

    for outcome in [
        harness.handler.on_stop(&execution_id).await,
        harness.handler.recheck_for_pr(&execution_id).await,
        harness.handler.on_stop(&execution_id).await,
    ] {
        assert!(matches!(outcome, StopOutcome::WorkerWaitPending { .. }), "{outcome:?}");
    }
    let execution = db.get_execution(&execution_id).unwrap();
    assert!(execution.status.is_live());
    assert!(execution.finished_at.is_none());
    assert!(db.execution_stop_seen(&execution_id).unwrap());
    let WorkItem::Task(task) = db.get_work_item(&revision).unwrap() else {
        panic!("expected revision task")
    };
    assert_eq!(task.status, TaskStatus::Active);
    assert!(harness.pane.calls.lock().await.is_empty());
    assert!(harness.cube.release_calls.lock().await.is_empty());
    assert!(harness.probes.snapshot().is_empty());
    assert_eq!(harness.handler.staged_pr_urls.get(&execution_id).as_deref(), Some(PR));
    assert!(harness.handler.wait_registry.active(&execution_id, now).is_some());
    assert!(
        harness
            .handler
            .pending_background_nudge_execution_ids()
            .contains(&execution_id)
    );

    // A lapsed declaration must not turn this into a permanent completion hold.
    declare_wait(&harness.handler, &execution_id, 1, now - 2);
    let outcome = harness.handler.on_stop(&execution_id).await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(harness.cube.release_calls.lock().await.as_slice(), ["lease-1"]);
}

#[tokio::test]
async fn staged_revision_without_wait_still_finalizes_at_stop() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let harness = staged_harness(db.clone(), &execution_id);
    let outcome = harness.handler.on_stop(&execution_id).await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(harness.cube.release_calls.lock().await.as_slice(), ["lease-1"]);
}

#[tokio::test]
async fn disabling_wait_guard_restores_staged_stop_completion_immediately() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let mut harness = staged_harness(db.clone(), &execution_id);
    harness.handler.feature_flags = Arc::new(
        harness
            .handler
            .feature_flags
            .with_path(workspace.path().join("feature-flags.toml")),
    );
    declare_wait(
        &harness.handler,
        &execution_id,
        1800,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    );
    assert!(matches!(
        harness.handler.on_stop(&execution_id).await,
        StopOutcome::WorkerWaitPending { .. }
    ));
    harness.handler.feature_flags.set(FLAG, false).unwrap();
    let outcome = harness.handler.on_stop(&execution_id).await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
}

#[tokio::test]
async fn explicit_done_can_complete_a_revision_during_its_wait() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _, _, execution_id) = revision_fixture(workspace.path(), PR, "old-head");
    let harness = staged_harness(db.clone(), &execution_id);
    declare_wait(
        &harness.handler,
        &execution_id,
        1800,
        boss_engine_utils::epoch_time::now_epoch_secs(),
    );
    assert!(matches!(
        harness.handler.on_stop(&execution_id).await,
        StopOutcome::WorkerWaitPending { .. }
    ));
    declare_delivered(&db, &execution_id);
    let outcome = harness
        .handler
        .finalize_declared_run_done(&execution_id, boss_protocol::RunDoneOutcome::Delivered)
        .await;
    assert!(matches!(outcome, StopOutcome::PrDetected { .. }), "{outcome:?}");
    assert_eq!(
        db.get_execution(&execution_id).unwrap().status,
        ExecutionStatus::Completed
    );
    assert_eq!(harness.cube.release_calls.lock().await.as_slice(), ["lease-1"]);
}
