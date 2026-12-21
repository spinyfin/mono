//! Drain-loop and failure-recovery behaviour of the `claimed` dispatch CAS.
//!
//! Shared fixtures live in [`super::helpers`].

use super::helpers::*;
use boss_protocol::ExecutionKind;

#[tokio::test]
async fn queue_wait_changes_and_claims_refresh_the_board_without_repeated_hold_notifications() {
    let dir = tempdir().unwrap();
    let db =
        Arc::new(boss_engine_runtime::work::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Waiting for capacity");
    db.reconcile_product_executions(&product.id).unwrap();
    let publisher = Arc::new(boss_engine_test_support::RecordingPublisher::default());
    let lease_db = db.clone();
    let lease_task = chore.id.clone();
    let cube = FakeCubeClient {
        on_lease: Some(Arc::new(move || {
            let runtime = lease_db.get_task_runtime(&lease_task).unwrap();
            assert_eq!(runtime.execution_status, Some(ExecutionStatus::Claimed));
            assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("leasing_workspace"));
        })),
        ..Default::default()
    };
    let coordinator = Arc::new(ExecutionCoordinator::with_publisher(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(cube),
        Arc::new(FakeExecutionRunner {
            pending: true,
            ..Default::default()
        }),
        publisher.clone(),
    ));
    let worker = coordinator.worker_pool().claim_worker("exec_busy", None).await.unwrap();
    coordinator.drain_ready_queue_for_test().await;
    let runtime = db.get_task_runtime(&chore.id).unwrap();
    assert_eq!(runtime.execution_status, Some(ExecutionStatus::Ready));
    assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("pool_exhausted"));
    assert_eq!(
        *publisher.events.lock().await,
        vec![(product.id.clone(), chore.id.clone(), "dispatch_wait_changed".into())]
    );
    assert_eq!(
        publisher.runtime_reasons().await,
        vec!["dispatch_wait_changed".to_owned()],
        "a wait-reason change touches one card's runtime, never the board's shape"
    );
    coordinator.drain_ready_queue_for_test().await;
    assert_eq!(
        publisher.events.lock().await.len(),
        1,
        "unchanged holds must not refetch the board every pass"
    );

    coordinator.worker_pool().release_worker(&worker, None).await;
    coordinator.drain_ready_queue_for_test().await;
    assert!(
        publisher
            .events
            .lock()
            .await
            .iter()
            .any(|(pid, id, reason)| { pid == &product.id && id == &chore.id && reason == "dispatch_claimed" })
    );
    assert!(
        publisher
            .runtime_reasons()
            .await
            .contains(&"dispatch_claimed".to_owned()),
        "claiming a slot replaces the capacity hold with startup progress"
    );
    let runtime = db.get_task_runtime(&chore.id).unwrap();
    assert_eq!(runtime.execution_status, Some(ExecutionStatus::Claimed));
    assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("dispatching"));
    wait_for_execution_status(&db, runtime.execution_id.as_deref().unwrap(), ExecutionStatus::Running).await;
    assert!(db.get_task_runtime(&chore.id).unwrap().dispatch_wait_reason.is_none());
    let reasons = publisher.runtime_reasons().await;
    for phase in ["workspace_leasing", "workspace_preparing"] {
        assert!(reasons.iter().any(|reason| reason == phase), "{reasons:?}");
    }
}

/// Drain-loop chain hold must revert the pickup claim so a serialized row
/// stays `ready` rather than stranding in `claimed`.
#[tokio::test]
async fn drain_chain_hold_leaves_row_ready_not_claimed() {
    let dir = tempdir().unwrap();
    let db =
        Arc::new(boss_engine_runtime::work::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());

    let pr_url = "https://github.com/spinyfin/mono/pull/2823";
    let (_, root_id) = make_pr_review_fixture(&db, Some(pr_url));
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            rusqlite::params![root_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks (id, product_id, kind, name, description, status, created_at, updated_at, parent_task_id)
             SELECT 'task_rev_claim_hold', product_id, 'revision', 'Fix review findings', '', 'todo', '1', '1', ?1
             FROM tasks WHERE id = ?1",
            rusqlite::params![root_id],
        )
        .unwrap();
    }

    let _root_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(root_id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();

    let revision_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id("task_rev_claim_hold")
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .pr_url(pr_url.to_owned())
                .build(),
        )
        .unwrap();

    let cube = Arc::new(FakeCubeClient::default());
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        cube.clone(),
        Arc::new(FakeExecutionRunner {
            pending: true,
            ..FakeExecutionRunner::default()
        }),
    ));
    coordinator.kick();

    let mut wait_reason = None;
    for _ in 0..200 {
        let execution = db.get_execution(&revision_exec.id).unwrap();
        wait_reason = execution.dispatch_wait_reason.clone();
        if wait_reason.is_some() {
            assert_eq!(
                execution.status,
                ExecutionStatus::Ready,
                "chain-hold deferral must revert the drain claim"
            );
            assert_eq!(
                execution.pre_start_failure_count, 0,
                "chain-serialized deferral must not count as a spawn failure"
            );
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert!(wait_reason.is_some(), "drain must stamp a chain-serialized wait reason");
    assert!(
        cube.lease_calls.lock().await.is_empty(),
        "chain hold must not lease a workspace"
    );
}

/// Merge-order stagger must stamp `dispatch_not_before` on a drain-claimed
/// row and Drop must return the row to `ready`.
#[tokio::test]
async fn drain_stagger_stamps_dispatch_not_before_and_returns_to_ready() {
    let dir = tempdir().unwrap();
    let db =
        Arc::new(boss_engine_runtime::work::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let first = create_test_chore(&db, product.id.clone(), "First");
    let later = create_test_chore(&db, product.id.clone(), "Later");
    {
        let conn = db.connect().unwrap();
        boss_engine_runtime::work_dependencies::insert_edge(
            &conn,
            &later.id,
            &first.id,
            boss_engine_runtime::work_dependencies::RELATION_MERGE_ORDER,
            "1",
        )
        .unwrap();
    }

    let later_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(later.id.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .priority(100)
                .build(),
        )
        .unwrap();

    let mut coordinator = ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        Arc::new(FakeExecutionRunner {
            pending: true,
            ..FakeExecutionRunner::default()
        }),
    );
    coordinator.set_merge_order_stagger_secs(60);
    let coordinator = Arc::new(coordinator);
    coordinator.kick();

    for _ in 0..200 {
        let execution = db.get_execution(&later_exec.id).unwrap();
        if execution.dispatch_not_before.is_some() {
            assert_eq!(
                execution.status,
                ExecutionStatus::Ready,
                "stagger deferral must revert the drain claim; got {:?}",
                execution.status
            );
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "stagger never stamped dispatch_not_before; status={:?}",
        db.get_execution(&later_exec.id).unwrap().status
    );
}

/// `recover_failed_dispatch` records a pre-start failure on a still-claimed
/// row and returns it to `ready`.
#[tokio::test]
async fn recover_failed_dispatch_records_pre_start_failure_and_unclaims() {
    let dir = tempdir().unwrap();
    let db =
        Arc::new(boss_engine_runtime::work::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();
    assert_eq!(
        db.claim_execution_for_dispatch(&execution_id).unwrap(),
        boss_engine_runtime::work::DispatchClaimOutcome::Won
    );
    let execution = db.get_execution(&execution_id).unwrap();

    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            Arc::new(FakeCubeClient::default()),
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![Duration::from_secs(30)]),
    );
    coordinator
        .recover_failed_dispatch_for_test(&execution, "worker-1", &anyhow!("cube setup exploded"))
        .await;

    let after = db.get_execution(&execution_id).unwrap();
    assert_eq!(after.status, ExecutionStatus::Ready);
    assert_eq!(after.pre_start_failure_count, 1);
}

/// A panic inside the detached spawn must not leave the row `claimed`.
#[tokio::test]
async fn spawn_panic_during_lease_reverts_claimed_to_ready() {
    let dir = tempdir().unwrap();
    let db =
        Arc::new(boss_engine_runtime::work::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Cleanup");
    db.reconcile_product_executions(&product.id).unwrap();
    let execution_id = db.list_executions(Some(&chore.id)).unwrap()[0].id.clone();

    let cube = Arc::new(FakeCubeClient {
        panic_on_next_lease: AtomicBool::new(true),
        ..FakeCubeClient::default()
    });
    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        cube,
        Arc::new(FakeExecutionRunner {
            pending: true,
            ..FakeExecutionRunner::default()
        }),
    ));
    coordinator.kick();

    for _ in 0..200 {
        let status = db.get_execution(&execution_id).unwrap().status;
        if status == ExecutionStatus::Ready {
            assert_eq!(
                db.get_execution(&execution_id).unwrap().pre_start_failure_count,
                0,
                "a panicked spawn must unclaim without counting a pre-start failure"
            );
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "claimed row was not reverted after spawn panic; status={:?}",
        db.get_execution(&execution_id).unwrap().status
    );
}

#[tokio::test]
async fn heartbeat_publishes_elapsed_deadline_without_a_database_write() {
    let dir = tempdir().unwrap();
    let db =
        Arc::new(boss_engine_runtime::work::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    let product = create_test_product(&db);
    let chore = create_test_chore(&db, product.id.clone(), "Waiting for capacity");
    db.reconcile_product_executions(&product.id).unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let execution = db.list_executions(Some(&chore.id)).unwrap().remove(0);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET dispatch_not_before = ?2, dispatch_wait_reason = 'pool_exhausted' WHERE id = ?1",
            rusqlite::params![execution.id, (now + 10).to_string()],
        )
        .unwrap();
    let publisher = Arc::new(boss_engine_test_support::RecordingPublisher::default());
    let coordinator = ExecutionCoordinator::with_publisher(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        Arc::new(FakeExecutionRunner::default()),
        publisher.clone(),
    );
    let mut previous = None;
    coordinator.refresh_queued_displays(&mut previous, now).await;
    assert!(
        previous.as_ref().unwrap()[&chore.id]
            .display
            .text
            .contains("next attempt")
    );
    assert!(
        publisher.events.lock().await.is_empty(),
        "the first pass seeds without republishing the boot snapshot"
    );
    coordinator.refresh_queued_displays(&mut previous, now + 1).await;
    assert!(
        publisher.events.lock().await.is_empty(),
        "unchanged text is not republished"
    );
    coordinator.refresh_queued_displays(&mut previous, now + 10).await;
    assert_eq!(
        previous.as_ref().unwrap()[&chore.id].display.text,
        "Queued — worker pool full"
    );
    assert_eq!(publisher.runtime_reasons().await, vec!["queued_display_changed"]);
    assert_eq!(
        publisher.events.lock().await[0],
        (product.id, chore.id, "queued_display_changed".into())
    );
}

/// The scheduler's claim-lost tail must not free a slot a replacement already
/// holds. `dispatch_claimed_execution` is given the worker id after a
/// replacement has claimed it; the lost DB claim releases only if this
/// execution still owns the slot.
#[tokio::test]
async fn claim_lost_cleanup_does_not_release_a_replacement_claim() {
    let dir = tempdir().unwrap();
    let db =
        Arc::new(boss_engine_runtime::work::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let old_chore = create_test_chore(&db, product.id.clone(), "old");
    let replacement_chore = create_test_chore(&db, product.id.clone(), "replacement");
    let old_id = create_spawned_execution(&db, &old_chore.id, 4242);
    let replacement = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(replacement_chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let old_exec = db.get_execution(&old_id).unwrap();

    let coordinator = Arc::new(ExecutionCoordinator::new(
        db.clone(),
        WorkerPool::new(1),
        Arc::new(FakeCubeClient::default()),
        Arc::new(FakeExecutionRunner::default()),
    ));
    let worker = coordinator
        .worker_pool()
        .claim_worker(&replacement.id, None)
        .await
        .unwrap();
    coordinator.scheduling_active().store(true, Ordering::Release);
    coordinator.scheduling_pending().store(false, Ordering::Release);

    coordinator
        .dispatch_claimed_execution_for_test(&old_exec, &worker, "interactive", false, DispatchAdmission::Queued)
        .await;

    assert_eq!(
        coordinator.claim_holder(&worker).await.as_deref(),
        Some(replacement.id.as_str()),
        "claim-lost cleanup must leave the replacement's claim in place",
    );
    assert!(
        !coordinator.scheduling_pending().load(Ordering::Acquire),
        "claim-lost cleanup must not kick dispatch when the slot belongs to a replacement"
    );
}

/// The scheduler's `schedule_execution` error tail must not free a slot a
/// replacement already holds. The failing dispatch never owned the claim.
#[tokio::test]
async fn schedule_error_cleanup_does_not_release_a_replacement_claim() {
    let dir = tempdir().unwrap();
    let db =
        Arc::new(boss_engine_runtime::work::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap());
    seed_local_claude_driver(&db);
    let product = create_test_product(&db);
    let replacement_chore = create_test_chore(&db, product.id.clone(), "replacement");
    let ready_chore = create_test_chore(&db, product.id.clone(), "ready");
    let replacement = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(replacement_chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let ready = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(ready_chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();

    let cube = Arc::new(FakeCubeClient {
        fail_ensure: true,
        ..FakeCubeClient::default()
    });
    let coordinator = Arc::new(
        ExecutionCoordinator::new(
            db.clone(),
            WorkerPool::new(1),
            cube,
            Arc::new(FakeExecutionRunner::default()),
        )
        .with_pre_start_retry_delays(vec![]),
    );
    let worker = coordinator
        .worker_pool()
        .claim_worker(&replacement.id, None)
        .await
        .unwrap();
    coordinator.scheduling_active().store(true, Ordering::Release);
    coordinator.scheduling_pending().store(false, Ordering::Release);

    coordinator
        .dispatch_claimed_execution_for_test(&ready, &worker, "interactive", false, DispatchAdmission::Queued)
        .await;

    for _ in 0..200 {
        if db.get_execution(&ready.id).unwrap().status != ExecutionStatus::Claimed {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert_ne!(
        db.get_execution(&ready.id).unwrap().status,
        ExecutionStatus::Claimed,
        "the failed dispatch must leave the claimed CAS",
    );
    assert_eq!(
        coordinator.claim_holder(&worker).await.as_deref(),
        Some(replacement.id.as_str()),
        "schedule-error cleanup must leave the replacement's claim in place",
    );
    assert!(
        !coordinator.scheduling_pending().load(Ordering::Acquire),
        "schedule-error cleanup must not kick dispatch when the slot belongs to a replacement"
    );
}
