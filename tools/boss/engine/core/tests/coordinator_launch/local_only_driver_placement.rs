//! Placement of drivers that cannot launch on a remote host, exercised with
//! the Bedrock driver, against the remote-capable Claude driver.

use super::dispatch::RecordingHostAdapterProvider;
use super::helpers::*;

const REASON: &str = "zakalwe: driver bedrock requires a local host";

/// A database with `local` and the remote `zakalwe` (more free slots than
/// `local`), and one chore on `driver`. Each host reports the drivers given.
fn fleet(dir: &Path, driver: &str, local: &[&str], remote: &[&str]) -> (Arc<WorkDb>, String) {
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.join("boss.db")).unwrap());
    db.add_host("zakalwe", "user@zakalwe", 8, &[]).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id, "Placement");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            driver: Some(driver.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    // The fixtures stamp `driver=claude` on `local`, so replace afterwards.
    for (host, drivers) in [("local", local), ("zakalwe", remote)] {
        let caps: Vec<String> = std::iter::once("drivers-probed=true".to_owned())
            .chain(drivers.iter().map(|slug| format!("driver={slug}")))
            .collect();
        db.replace_auto_host_capabilities(host, &caps).unwrap();
    }
    (db, chore.id)
}

fn coordinator(db: &Arc<WorkDb>, cube: &Arc<FakeCubeClient>) -> ExecutionCoordinator {
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner)
        .with_pre_start_retry_delays(Vec::new())
}

fn ready_execution(db: &WorkDb, chore_id: &str) -> WorkExecution {
    let product_id = match db.get_work_item(chore_id).unwrap() {
        WorkItem::Chore(task) => task.product_id,
        other => panic!("expected a chore, got {other:?}"),
    };
    db.reconcile_product_executions(&product_id).unwrap();
    db.list_executions(Some(chore_id)).unwrap().pop().unwrap()
}

fn request_zakalwe(coordinator: ExecutionCoordinator, chore_id: &str) -> anyhow::Result<WorkExecution> {
    Arc::new(coordinator).request_execution_via_db(
        RequestExecutionInput::builder()
            .work_item_id(chore_id)
            .requested_host_id("zakalwe")
            .build(),
        Arc::new(boss_engine_runtime::live_worker_state::LiveWorkerStateRegistry::new()),
    )
}

#[tokio::test]
async fn bedrock_stays_local_when_a_remote_also_reports_it() {
    let dir = tempdir().unwrap();
    let (db, chore_id) = fleet(dir.path(), "bedrock", &["bedrock"], &["bedrock"]);
    let execution = ready_execution(&db, &chore_id);

    Arc::new(coordinator(&db, &Arc::new(FakeCubeClient::default()))).kick();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

    let run_ids = db.active_run_ids_for_execution(&execution.id).unwrap();
    assert_eq!(db.run_host(&run_ids[0]).unwrap().as_deref(), Some("local"));
}

#[tokio::test]
async fn bedrock_starts_no_worker_when_only_a_remote_reports_it() {
    for pinned in [false, true] {
        let dir = tempdir().unwrap();
        let (db, chore_id) = fleet(dir.path(), "bedrock", &["claude"], &["bedrock"]);
        let execution = ready_execution(&db, &chore_id);
        if pinned {
            db.set_execution_pinned_host(&execution.id, Some("zakalwe")).unwrap();
        }
        let cube = Arc::new(FakeCubeClient::default());
        let coordinator = Arc::new(coordinator(&db, &cube));
        let worker_id = coordinator
            .worker_pool()
            .claim_worker(&execution.id, None)
            .await
            .expect("worker available");

        let message = coordinator
            .schedule_execution_for_test(&execution, &worker_id, DispatchAdmission::Queued)
            .await
            .unwrap_err()
            .to_string();

        assert!(message.contains(REASON), "pinned={pinned}, got: {message}");
        assert!(!message.contains("zakalwe: missing driver"), "got: {message}");
        assert!(db.active_run_ids_for_execution(&execution.id).unwrap().is_empty());
        assert_eq!(cube.ensure_calls.lock().await.len(), 0);
    }
}

#[tokio::test]
async fn bedrock_refuses_a_request_for_a_remote_host() {
    let dir = tempdir().unwrap();
    let (db, chore_id) = fleet(dir.path(), "bedrock", &["claude"], &["bedrock"]);

    let message = request_zakalwe(coordinator(&db, &Arc::new(FakeCubeClient::default())), &chore_id)
        .unwrap_err()
        .to_string();

    assert!(message.contains(REASON), "got: {message}");
    assert!(db.list_executions(Some(&chore_id)).unwrap().is_empty());
}

#[tokio::test]
async fn kill_switch_off_admits_a_remote_host_by_binary_alone() {
    let dir = tempdir().unwrap();
    let (db, chore_id) = fleet(dir.path(), "bedrock", &["claude"], &["bedrock"]);
    db.set_metadata("local_only_driver_host_placement", "false").unwrap();

    request_zakalwe(coordinator(&db, &Arc::new(FakeCubeClient::default())), &chore_id).unwrap();
}

#[tokio::test]
async fn claude_is_still_placed_on_a_remote_host() {
    let dir = tempdir().unwrap();
    let (db, chore_id) = fleet(dir.path(), "claude", &[], &["claude"]);
    let execution = ready_execution(&db, &chore_id);
    let mut coordinator = coordinator(&db, &Arc::new(FakeCubeClient::default()));
    let provider = Arc::new(RecordingHostAdapterProvider::new(coordinator.host_adapter()));
    coordinator.set_host_adapter_provider(provider);

    Arc::new(coordinator).kick();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

    let run_ids = db.active_run_ids_for_execution(&execution.id).unwrap();
    assert_eq!(db.run_host(&run_ids[0]).unwrap().as_deref(), Some("zakalwe"));
}
