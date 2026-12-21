use super::helpers::*;

#[tokio::test]
async fn credential_failure_waits_without_charging_or_parking_the_item() {
    credential_failure_waits_for_driver("claude", "claude").await;
    credential_failure_waits_for_driver("agy-3p", "agy").await;
}

async fn credential_failure_waits_for_driver(driver: &str, owner: &'static str) {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    boss_engine_test_support::insert_host_capability(&db, "local", &format!("driver={driver}"), "auto");
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Credential recovery");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET driver=?1 WHERE id=?2",
            rusqlite::params![driver, chore.id],
        )
        .unwrap();
    db.reconcile_product_executions(&product.id).unwrap();
    let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
    let runner = Arc::new(FakeExecutionRunner {
        fail_credentials: true,
        credential_driver: owner,
        ..Default::default()
    });
    let recording = Arc::new(boss_engine_runtime::dispatch_events::RecordingDispatchEventSink::new());
    let coordinator = Arc::new(
        ExecutionCoordinator::new(db.clone(), WorkerPool::new(1), cube.clone(), runner.clone())
            .with_dispatch_events(recording.clone()),
    );
    let id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let execution = db.get_execution(&id).unwrap();
            if execution.status == ExecutionStatus::Ready && execution.dispatch_wait_reason.is_some() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let execution = db.get_execution(&id).unwrap();
    assert_eq!(
        (execution.pre_start_failure_count, execution.transient_failure_count),
        (0, 0)
    );
    assert_eq!(db.count_recent_terminal_executions(&chore.id, 0, None).unwrap(), 0);
    assert_eq!(db.list_executions(Some(&chore.id)).unwrap().len(), 1);
    assert_eq!(db.list_runs(&id).unwrap()[0].status, "cancelled");
    let WorkItem::Chore(item) = db.get_work_item(&chore.id).unwrap() else {
        panic!("expected chore");
    };
    assert_eq!(item.status.as_str(), "active");
    let attention = db.list_attention_items(&id).unwrap();
    assert!(
        attention
            .iter()
            .any(|item| item.kind == "driver_credentials_unavailable"
                && item.body_markdown.contains("provisioning worker home")
                && item.title.contains("sign in"))
    );
    assert!(
        recording
            .events_for(&id)
            .await
            .iter()
            .any(|event| event.details["class"] == "driver_credentials_unavailable")
    );
    for _ in 0..3 {
        coordinator.kick();
        tokio::task::yield_now().await;
    }
    assert_eq!(runner.calls.lock().await.len(), 1);
    assert_eq!(
        db.claim_execution_for_dispatch(&id).unwrap(),
        boss_work_db::DispatchClaimOutcome::Rejected
    );

    let generation = db.driver_credential_failures().unwrap()[owner].generation.clone();
    db.clear_driver_credential_failure(owner, &generation).unwrap();
    assert!(
        db.list_attention_items(&id)
            .unwrap()
            .iter()
            .all(|item| item.status == "resolved")
    );
    assert!(db.get_execution(&id).unwrap().dispatch_not_before.is_none());
}

#[tokio::test]
async fn disabled_credential_gate_retains_per_item_spawn_failure_handling() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    db.set_driver_credential_availability(false).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Legacy failure");
    db.reconcile_product_executions(&product.id).unwrap();
    let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        cube,
        Arc::new(FakeExecutionRunner {
            fail_credentials: true,
            ..Default::default()
        }),
    ));
    let id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(&db, &id, ExecutionStatus::Failed).await;
    assert_eq!(db.get_execution(&id).unwrap().pre_start_failure_count, 1);
    assert!(db.driver_credential_failures().unwrap().is_empty());
    assert!(
        db.list_attention_items(&id)
            .unwrap()
            .iter()
            .any(|item| item.kind == "pane_spawn_failed")
    );
}

#[tokio::test]
async fn persist_failure_uses_per_item_handling_instead_of_requeueing() {
    let dir = tempdir().unwrap();
    let db = Arc::new(boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Persist failure");
    db.reconcile_product_executions(&product.id).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "CREATE TRIGGER reject_credential_hold BEFORE INSERT ON metadata
             WHEN NEW.key = 'driver_credential_failures'
             BEGIN SELECT RAISE(ABORT, 'injected persist failure'); END;",
            [],
        )
        .unwrap();
    let cube = Arc::new(FakeCubeClient::default().with_real_workspace(dir.path()));
    let runner = Arc::new(FakeExecutionRunner {
        fail_credentials: true,
        ..Default::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        cube,
        runner.clone(),
    ));
    let id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    coordinator.kick();
    wait_for_execution_status(&db, &id, ExecutionStatus::Failed).await;
    let execution = db.get_execution(&id).unwrap();
    assert_eq!(execution.pre_start_failure_count, 1);
    assert!(db.driver_credential_failures().unwrap().is_empty());
    assert!(
        db.list_attention_items(&id)
            .unwrap()
            .iter()
            .any(|item| item.kind == "pane_spawn_failed")
    );
    coordinator.kick();
    tokio::task::yield_now().await;
    assert_eq!(runner.calls.lock().await.len(), 1);
}
