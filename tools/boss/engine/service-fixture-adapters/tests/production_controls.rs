//! Behavior tests exercising `boss_service_fixture_adapters` strictly against
//! production runtime and service library types.

use std::path::Path;
use std::sync::Arc;

use boss_engine_dispatch::coordinator::{DrainOutcome, ExecutionCoordinator};
use boss_engine_live_worker_state::LiveWorkerStateRegistry;
use boss_engine_runtime::lifecycle_adapter::CoreLifecycleServices;
use boss_engine_runtime::run_cost::{CaptureError, RunCostCapture};
use boss_execution_contracts::{DispatchAdmission, RunWaitState, WorkerPool};
use boss_protocol::{FrontendEvent, FrontendEventEnvelope, RequestExecutionInput, WorkerActivity, WorkerEvent};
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
    let (_dir, db) = boss_work_db_test_support::open_db();
    let capture = RunCostCapture::new();

    set_run_cost_persist_blocked(&capture, true);
    let err = capture
        .capture_and_persist(&db, "exec-missing", Path::new("/tmp/nonexistent.jsonl"), None)
        .await
        .expect_err("blocked capture must return transient error");
    assert!(
        matches!(err, CaptureError::Transient(ref msg) if msg == "run-cost persist blocked for test"),
        "unexpected error: {err:?}"
    );

    set_run_cost_persist_blocked(&capture, false);
    let err_after = capture
        .capture_and_persist(&db, "exec-missing", Path::new("/tmp/nonexistent.jsonl"), None)
        .await;
    assert!(
        !matches!(err_after, Err(CaptureError::Transient(ref msg)) if msg == "run-cost persist blocked for test"),
        "unblocked capture must not return the injected fault: {err_after:?}"
    );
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

    // Drain sees queue empty once no ready rows remain.
    coordinator.set_local_capability_discovery_pending(false);
    let outcome = drain_ready_queue(&coordinator).await;
    assert_eq!(outcome, DrainOutcome::QueueEmpty);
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
    let session = ProductionSession(sink);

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
