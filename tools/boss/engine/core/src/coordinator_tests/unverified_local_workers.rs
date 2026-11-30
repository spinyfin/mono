//! Coordinator-level tests proving local dispatch works immediately after
//! startup recovers an interrupted local spawn or clears a legacy stored hold
//! on upgrade.

use super::helpers::*;

use crate::run_reconcile::RunReconcileVerdict;
use crate::unverified_local_workers::classify_unverified_local_workers;
use boss_work_db::INTERRUPTED_SPAWN_REASON;

/// After startup classifies an interrupted local spawn (no tmux identity, no
/// pid) and a protected unverified worker (no tmux identity, live pid) and
/// reaps the interrupted one, an unrelated task validates `"local"`, is placed
/// on host `"local"`, and invokes the runner.
#[tokio::test]
async fn unrelated_task_launches_on_local_after_interrupted_and_protected_unverified_workers() {
    let dir = tempdir().unwrap();
    let db = Arc::new(WorkDb::open(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);

    let interrupted_chore = create_test_chore(&db, product.id.clone(), "Interrupted local spawn");
    let interrupted = create_old_execution(&db, &interrupted_chore.id);
    db.start_execution_run(&interrupted, "worker-1", "repo", "lease-int", "ws-int", "/tmp/ws-int")
        .unwrap();

    let live_chore = create_test_chore(&db, product.id.clone(), "Live unverified local worker");
    let live = create_old_execution(&db, &live_chore.id);
    db.start_execution_run(&live, "worker-2", "repo", "lease-live", "ws-live", "/tmp/ws-live")
        .unwrap();
    db.set_run_shell_pid_for_execution(&live, i64::from(std::process::id()))
        .unwrap();

    let report = classify_unverified_local_workers(&db).unwrap();
    assert_eq!(report.interrupted_execution_ids, vec![interrupted.clone()]);
    assert_eq!(report.protected_execution_ids, vec![live.clone()]);

    let reaped = report
        .reap(&db, &interrupted, &RunReconcileVerdict::Dead)
        .unwrap()
        .expect("interrupted spawn must be reaped");
    assert_eq!(reaped.status, ExecutionStatus::Orphaned);
    assert_eq!(reaped.last_error.as_deref(), Some(INTERRUPTED_SPAWN_REASON));
    assert_eq!(db.get_execution(&live).unwrap().status, ExecutionStatus::Running);

    let unrelated = create_test_chore(&db, product.id, "Unrelated work");
    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(2),
        cube.clone(),
        runner.clone(),
    ));

    coordinator
        .validate_requested_host_for_test(&unrelated.id, "local")
        .expect("local host must be eligible after unverified-worker recovery");

    let execution = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(unrelated.id.clone())
                .build(),
        )
        .unwrap();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

    let calls = runner.calls.lock().await;
    assert_eq!(calls.len(), 1, "runner must be invoked for the unrelated local task");
    assert_eq!(calls[0].1, execution.id);
    let host_id: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT host_id FROM work_runs WHERE execution_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
            [&execution.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(host_id, "local");
}

/// After upgrading a database that had a stored legacy
/// `local_worker_startup_quarantine` hold and open attention item, the
/// migration clears both and an unrelated task validates `"local"`, is placed
/// on host `"local"`, and invokes the runner.
#[tokio::test]
async fn unrelated_task_launches_on_local_after_legacy_hold_migration() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let product_id;
    {
        let db = WorkDb::open(db_path.clone()).unwrap();
        let product = create_test_product(&db);
        product_id = product.id.clone();
        let held = create_test_chore(&db, product.id, "Previously held task");
        db.set_metadata(
            "local_worker_startup_quarantine",
            &serde_json::json!({"executions": {"exec_historical": held.id}, "scan_error": null}).to_string(),
        )
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO work_attention_items
                     (id, execution_id, work_item_id, kind, status, title, body_markdown, created_at)
                 VALUES ('attn_hold', NULL, ?1, 'local_worker_startup_quarantine', 'open', 'held', 'held', '2026-01-01T00:00:00Z')",
                [&held.id],
            )
            .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM schema_migrations WHERE id = '20261130_1700_clear_local_dispatch_hold'",
                [],
            )
            .unwrap();
    }

    let db = Arc::new(WorkDb::open(db_path).unwrap());
    assert_eq!(db.get_metadata("local_worker_startup_quarantine").unwrap(), None);
    let attention_status: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT status FROM work_attention_items WHERE id = 'attn_hold'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attention_status, "resolved");

    seed_local_claude_driver(&db);
    let unrelated = create_test_chore(&db, product_id, "Unrelated post-migration work");
    let cube = Arc::new(FakeCubeClient::default());
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(2),
        cube.clone(),
        runner.clone(),
    ));

    coordinator
        .validate_requested_host_for_test(&unrelated.id, "local")
        .expect("local host must be eligible after the legacy-hold migration");

    let execution = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(unrelated.id.clone())
                .build(),
        )
        .unwrap();
    coordinator.kick();
    wait_for_execution_status(db.as_ref(), &execution.id, ExecutionStatus::Running).await;

    let calls = runner.calls.lock().await;
    assert_eq!(calls.len(), 1, "runner must be invoked after the legacy-hold migration");
    assert_eq!(calls[0].1, execution.id);
    let host_id: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT host_id FROM work_runs WHERE execution_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
            [&execution.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(host_id, "local");
}
