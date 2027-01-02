//! Behavior tests exercising `boss_service_fixture_adapters` strictly against
//! production runtime and service library types.

use std::path::Path;
use std::sync::Arc;

use boss_engine_dispatch::coordinator::{DrainOutcome, ExecutionCoordinator};
use boss_engine_live_worker_state::LiveWorkerStateRegistry;
use boss_engine_runtime::lifecycle_adapter::CoreLifecycleServices;
use boss_engine_runtime::run_cost::{CaptureError, RunCostCapture};
use boss_execution_contracts::{CubeClient, DispatchAdmission, RunWaitState, WorkerPool};
use boss_protocol::{
    ExecutionStatus, FrontendEvent, FrontendEventEnvelope, RequestExecutionInput, WorkerActivity, WorkerEvent,
};
use boss_service_fixture_adapters::{
    ProductionSession, always_succeeds_cube, always_succeeds_runner, drain_ready_queue, eager_init_called,
    fail_next_claimed_status_lookup, force_dispatch_at_claim, hook_event, make_session_sink, report_pr_created,
    reserve_board_dispatch, reset_eager_init, set_run_cost_persist_blocked, set_worker_activity, set_worker_spawn_time,
};
use boss_work_db::WorkDb;

fn make_coordinator(db: Arc<WorkDb>) -> Arc<ExecutionCoordinator> {
    let cube = always_succeeds_cube();
    let runner = always_succeeds_runner();
    let host_adapter: Arc<dyn boss_execution_contracts::HostAdapter> = Arc::new(
        boss_engine_runtime::host_adapter::LocalHostAdapter::new(Arc::clone(&cube), Arc::clone(&runner)),
    );
    let publisher: Arc<dyn boss_execution_contracts::ExecutionPublisher> =
        Arc::new(boss_execution_contracts::NoopExecutionPublisher);
    let lifecycle: Arc<dyn boss_execution_contracts::LifecycleServices> = CoreLifecycleServices::new(Arc::clone(&db));
    Arc::new(ExecutionCoordinator::with_host_adapter_and_publisher(
        db,
        WorkerPool::new(1),
        host_adapter,
        publisher,
        lifecycle,
    ))
}

#[test]
fn live_worker_controls_mutate_production_registry() {
    let registry = LiveWorkerStateRegistry::new();
    registry.register_spawn(1, "run-prod-1".to_owned(), "model", 42, None);

    set_worker_spawn_time(&registry, 1, 0);
    assert_eq!(registry.mark_stalled_spawns(100, 10), vec![1]);

    set_worker_activity(&registry, 1, WorkerActivity::Errored);
    assert_eq!(registry.get(1).expect("slot 1").activity, WorkerActivity::Errored);
}

#[tokio::test]
async fn run_cost_persist_block_holds_and_releases_production_capture() {
    let (dir, db) = boss_work_db_test_support::open_db();
    let product = boss_work_db_test_support::create_product(&db);
    let chore = boss_work_db_test_support::create_test_chore(&db, &product, "capture replay");
    let execution = boss_work_db_test_support::create_ready_chore_execution(&db, &chore.id);
    db.start_execution_run(&execution.id, "worker", "repo", "lease", "workspace", "/tmp/ws")
        .unwrap();
    let path = dir.path().join("session.jsonl");
    std::fs::write(&path, concat!(
        r#"{"type":"assistant","message":{"id":"message","model":"claude-opus-4-6","usage":{"input_tokens":50,"output_tokens":9}}}"#,
        "\n",
    )).unwrap();
    let capture = RunCostCapture::new();
    set_run_cost_persist_blocked(&capture, true);
    for _ in 0..2 {
        let err = capture
            .capture_and_persist(&db, &execution.id, &path, None)
            .await
            .unwrap_err();
        assert!(matches!(err, CaptureError::Transient(ref msg) if msg == "run-cost persist blocked for test"));
        assert!(
            !capture.has_tail(&execution.id),
            "blocked capture must not consume transcript bytes"
        );
        let records = db.cost_records_for_window(0, i64::MAX).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].input_tokens, None);
        assert_eq!(records[0].output_tokens, None);
    }
    set_run_cost_persist_blocked(&capture, false);
    assert!(
        capture
            .capture_and_persist(&db, &execution.id, &path, None)
            .await
            .unwrap()
    );
    assert!(capture.has_tail(&execution.id));
    let records = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(records[0].input_tokens, Some(50));
    assert_eq!(records[0].output_tokens, Some(9));
    // Replaying the same bytes must not double-count the persisted usage.
    capture
        .capture_and_persist(&db, &execution.id, &path, None)
        .await
        .unwrap();
    let replay = db.cost_records_for_window(0, i64::MAX).unwrap();
    assert_eq!(replay[0].input_tokens, Some(50));
    assert_eq!(replay[0].output_tokens, Some(9));
}

#[tokio::test]
async fn execution_doubles_succeed_against_production_contracts() {
    let (_dir, db) = boss_work_db_test_support::open_db();
    let product = boss_work_db_test_support::create_product(&db);
    let chore = boss_work_db_test_support::create_test_chore(&db, &product, "double check");
    let execution = boss_work_db_test_support::create_ready_chore_execution(&db, &chore.id);
    let work_item = db.get_work_item(&chore.id).unwrap();

    let cube = always_succeeds_cube();
    let repo = cube.ensure_repo("git@github.com:spinyfin/mono.git").await.unwrap();
    assert_eq!(repo.repo_id, "test-repo");
    let lease = cube
        .lease_workspace(&repo.repo_id, "task", None, false, &[])
        .await
        .unwrap();
    assert_eq!(lease.workspace_id, "test-workspace-001");
    let change = cube.create_change(&lease.workspace_path, "title").await.unwrap();
    assert_eq!(change.change_id, "test-change-1");
    assert_eq!(
        cube.positioned_parent(&lease.workspace_path).await.unwrap(),
        "test-positioned-parent"
    );

    let runner = always_succeeds_runner();
    let outcome = runner
        .run_execution("worker-1", &execution, &work_item, &lease.workspace_path, None)
        .await
        .unwrap();
    assert_eq!(outcome.wait_state, RunWaitState::WorkerPaneAlive);
}

#[tokio::test]
async fn coordinator_controls_operate_on_production_coordinator() {
    let (_dir, db) = boss_work_db_test_support::open_db();
    let db = Arc::new(db);
    let product = boss_work_db_test_support::create_product(&db);
    let chore = boss_work_db_test_support::create_test_chore(&db, &product, "coord controls");
    let execution = boss_work_db_test_support::create_ready_chore_execution(&db, &chore.id);
    let coordinator = make_coordinator(Arc::clone(&db));

    // Reserve blocks a competing forced claim until dropped.
    let reservation = reserve_board_dispatch(&coordinator, &execution);
    let claim = db.claim_execution_for_dispatch(&execution.id).unwrap();
    assert!(matches!(claim, boss_work_db::DispatchClaimOutcome::Won));
    let input = RequestExecutionInput {
        work_item_id: chore.id.clone(),
        force: true,
        ..Default::default()
    };
    let err = force_dispatch_at_claim(
        &coordinator,
        &execution.id,
        input.clone(),
        DispatchAdmission::OperatorForced,
    )
    .await
    .expect_err("active reservation must conflict with forced claim");
    assert!(err.to_string().contains("already being dispatched"), "got {err:#}");
    drop(reservation);

    // Fault injection on claimed-status lookup is consumed once before DB lookup.
    fail_next_claimed_status_lookup(&coordinator, "injected lookup failure");
    coordinator.set_local_capability_discovery_pending(true);
    let spawned_res =
        force_dispatch_at_claim(&coordinator, &execution.id, input, DispatchAdmission::OperatorForced).await;
    assert!(spawned_res.is_ok(), "admission itself succeeds: {spawned_res:?}");

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if db.get_execution(&execution.id).unwrap().status != ExecutionStatus::Claimed
                && coordinator.worker_pool().claims().await.is_empty()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("lookup failure must recover the claim and release the slot while discovery is pending");
    assert!(
        db.list_runs(&execution.id).unwrap().is_empty(),
        "failed lookup must not start a run"
    );
    coordinator.set_local_capability_discovery_pending(false);
    assert_eq!(drain_ready_queue(&coordinator).await, DrainOutcome::QueueEmpty);

    // A fresh forced dispatch on the same coordinator must pass the lookup
    // without reinjecting: the fault above is consumed exactly once.
    let next_chore = boss_work_db_test_support::create_test_chore(&db, &product, "second dispatch");
    let next = boss_work_db_test_support::create_ready_chore_execution(&db, &next_chore.id);
    assert!(matches!(
        db.claim_execution_for_dispatch(&next.id).unwrap(),
        boss_work_db::DispatchClaimOutcome::Won
    ));
    force_dispatch_at_claim(
        &coordinator,
        &next.id,
        RequestExecutionInput {
            work_item_id: next_chore.id.clone(),
            force: true,
            ..Default::default()
        },
        DispatchAdmission::OperatorForced,
    )
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while db.list_runs(&next.id).unwrap().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("second dispatch must get past the consumed lookup fault and start a run");
}

#[test]
fn build_info_observation_seam_works_on_production_crate() {
    reset_eager_init();
    assert!(!eager_init_called());
    boss_engine_runtime::build_info::init();
    assert!(eager_init_called());
}

#[test]
fn hook_event_resolves_with_default_driver_and_no_peer_pid() {
    let incoming = hook_event(
        WorkerEvent::PostToolUse {
            session_id: "s-1".into(),
            tool_name: "Bash".into(),
            tool_input: Default::default(),
            tool_response: Default::default(),
        },
        Some("run-1".into()),
        Some("/tmp/transcript".into()),
    );
    assert_eq!(incoming.run_id.as_deref(), Some("run-1"));
    assert_eq!(incoming.transcript_path.as_deref(), Some("/tmp/transcript"));
    assert_eq!(incoming.connection.peer_pid, None);
    assert!(matches!(incoming.event, WorkerEvent::PostToolUse { .. }));
}

#[tokio::test]
async fn production_session_uses_next_laned_and_preserves_acknowledgement() {
    let sink = make_session_sink();
    let envelope =
        FrontendEventEnvelope::response("req-ack".to_owned(), FrontendEvent::ProductsList { products: vec![] });
    let delivered = sink.enqueue_response_awaiting_delivery(envelope);
    let session: Box<dyn boss_engine_app_test_support::session_fixtures::FixtureSession> =
        Box::new(ProductionSession(sink));

    let received = session.next().await.expect("queued response");
    assert_eq!(received.request_id.as_deref(), Some("req-ack"));
    session.complete_response_delivery(received.request_id.as_deref(), true);
    assert!(delivered.await.unwrap());
    session.close();
    assert!(session.next().await.is_none());
}

#[test]
fn report_pr_created_applies_proposal_on_production_work_db() {
    let (_dir, db) = boss_work_db_test_support::open_db();
    let product = boss_work_db_test_support::create_product(&db);
    let chore = boss_work_db_test_support::create_test_chore(&db, &product, "pr created");
    let execution = boss_work_db_test_support::create_ready_chore_execution(&db, &chore.id);
    report_pr_created(&db, &execution.id, "https://github.com/test/repo/pull/9999");
}

struct CustomProductionCube;
boss_execution_fixture_recipes::stub_cube_client!([boss_execution_contracts] CustomProductionCube {
    async fn release_workspace(&self, lease: &str) -> anyhow::Result<()> {
        anyhow::ensure!(lease == "expected", "override called");
        Ok(())
    }
});

#[tokio::test]
async fn custom_production_cube_inherits_stub_and_trait_defaults() {
    let cube = CustomProductionCube;
    cube.release_workspace("expected").await.unwrap();
    assert!(cube.release_workspace("other").await.is_err());
    assert!(cube.list_workspaces().await.unwrap().is_empty());
    assert_eq!(
        cube.positioned_parent(Path::new("/tmp")).await.unwrap(),
        "test-positioned-parent"
    );
    assert!(cube.goto_workspace_revision(Path::new("/tmp"), "sha").await.is_err());
    let panic = tokio::spawn(async { CustomProductionCube.ensure_repo("unused").await })
        .await
        .unwrap_err();
    assert!(
        panic.is_panic(),
        "unlisted required methods retain their unimplemented default"
    );
}

mod app_fixture_controls;

#[tokio::test]
async fn pool_observation_preserves_idle_overflow_slots() {
    use boss_service_fixture_adapters::WorkerPoolFixtureExt;
    let pool = WorkerPool::new(1);
    for index in 0..pool.hard_cap() {
        pool.claim_worker_force(&format!("busy-{index}"), None).await.unwrap();
    }
    let overflow = pool
        .claim_worker_force_with_overflow("overflow", None, true)
        .await
        .unwrap();
    assert_eq!(pool.idle_count().await, 0);
    pool.release_worker(&overflow, None).await;
    // The public scheduling view intentionally hides overflow; the fixture
    // observation must retain the original all-slots accounting semantics.
    assert!(pool.slot_views().await.iter().all(|slot| slot.occupied));
    assert_eq!(pool.idle_count().await, 1);
}

#[tokio::test]
async fn recapture_drain_awaits_only_the_selected_execution() {
    use boss_service_fixture_adapters::RunCostFixtureExt;
    use std::future::{Future, poll_fn};
    use std::task::Poll;
    let capture = Arc::new(RunCostCapture::new());
    let (release, wait) = tokio::sync::oneshot::channel();
    capture.track_delayed_recapture(
        "selected",
        tokio::spawn(async move {
            wait.await.unwrap();
        }),
    );
    let (other_release, other_wait) = tokio::sync::oneshot::channel();
    capture.track_delayed_recapture(
        "other",
        tokio::spawn(async move {
            other_wait.await.unwrap();
        }),
    );
    let mut draining = std::pin::pin!(capture.drain_delayed_recapture("selected"));
    assert!(poll_fn(|cx| Poll::Ready(draining.as_mut().poll(cx).is_pending())).await);
    release.send(()).unwrap();
    draining.await;
    other_release.send(()).unwrap();
    capture.drain_delayed_recapture("other").await;
}
