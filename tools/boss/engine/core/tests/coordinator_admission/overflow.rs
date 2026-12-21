//! Explicit overflow launches use the normal runner and teardown paths.
use super::helpers::*;
use boss_protocol::worker_identity::MAX_WORKER_OVERFLOW;

#[tokio::test]
async fn explicit_overflow_launch_starts_and_releases_on_exit() {
    let dir = tempdir().unwrap();
    let db =
        Arc::new(boss_engine_runtime::work::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Urgent fix");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    let pool = WorkerPool::new(MAX_WORKER_POOL_SIZE);
    for n in 0..MAX_WORKER_POOL_SIZE {
        pool.claim_working(&format!("regular-{n}"), None).await.unwrap();
    }
    let runner = Arc::new(FakeExecutionRunner {
        wait_state: Some(RunWaitState::Terminal),
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        pool.clone(),
        Arc::new(FakeCubeClient::default()),
        runner.clone(),
    ));
    let worker = coordinator
        .force_dispatch_with_overflow(&execution.id, DispatchAdmission::OperatorForced, true)
        .await
        .unwrap();
    assert_eq!(worker, "worker-33");
    for _ in 0..200 {
        if !pool.claimed_execution_ids().await.contains(&execution.id) {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(runner.calls.lock().await.len(), 1, "overflow must reach the runner");
    assert!(
        !pool.claimed_execution_ids().await.contains(&execution.id),
        "exit must release overflow"
    );
    assert_eq!(pool.busy_count().await, MAX_WORKER_POOL_SIZE);
    assert_eq!(
        pool.claim_worker_force_with_overflow("next", None, true)
            .await
            .as_deref(),
        Some("worker-33")
    );
}

#[tokio::test]
async fn overflow_keeps_automatic_dispatch_at_its_admission_cap() {
    let dir = tempdir().unwrap();
    let db =
        Arc::new(boss_engine_runtime::work::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Automatic work");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    let pool = WorkerPool::new(MAX_WORKER_POOL_SIZE);
    for n in 0..MAX_WORKER_POOL_SIZE {
        pool.claim_working(&format!("regular-{n}"), None).await.unwrap();
    }
    let overflow = pool
        .claim_worker_force_with_overflow("manual", None, true)
        .await
        .unwrap();
    pool.mark_working(&overflow).await;
    // A regular slot is free, but overflow keeps the busy count at the cap.
    pool.release_worker("worker-1", None).await;
    let runner = Arc::new(FakeExecutionRunner {
        pending: true,
        ..FakeExecutionRunner::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        pool.clone(),
        Arc::new(FakeCubeClient::default()),
        runner.clone(),
    ));
    coordinator
        .set_max_concurrent_interactive_workers(MAX_WORKER_POOL_SIZE)
        .unwrap();
    coordinator.drain_ready_queue_for_test().await;
    let held = db.get_execution(&execution.id).unwrap();
    assert_eq!(held.status, ExecutionStatus::Ready);
    assert!(
        held.dispatch_wait_reason
            .unwrap()
            .contains("Waiting for an available worker")
    );
    assert!(runner.calls.lock().await.is_empty());
    coordinator.release_worker_and_kick(&overflow, "manual", None).await;
    for _ in 0..200 {
        if !runner.calls.lock().await.is_empty() {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        runner.calls.lock().await.len(),
        1,
        "release should unblock automatic admission"
    );
}

#[tokio::test]
async fn explicit_overflow_limit_names_the_limit_without_spawning() {
    let dir = tempdir().unwrap();
    let db =
        Arc::new(boss_engine_runtime::work::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Beyond overflow limit");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution = db.list_executions(Some(&chore.id)).unwrap().pop().unwrap();
    let pool = WorkerPool::new(MAX_WORKER_POOL_SIZE);
    for n in 0..MAX_WORKER_POOL_SIZE + MAX_WORKER_OVERFLOW {
        pool.claim_worker_force_with_overflow(&format!("busy-{n}"), None, true)
            .await
            .unwrap();
    }
    let runner = Arc::new(FakeExecutionRunner::default());
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        pool.clone(),
        Arc::new(FakeCubeClient::default()),
        runner.clone(),
    ));
    let error = coordinator
        .force_dispatch_with_overflow(&execution.id, DispatchAdmission::OperatorForced, true)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("overflow limit (8) reached"), "{error}");
    assert!(runner.calls.lock().await.is_empty());
    assert!(!pool.claimed_execution_ids().await.contains(&execution.id));
}
