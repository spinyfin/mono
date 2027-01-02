use super::*;
use boss_client_grpc::{PendingWorkState, StartWorkOutcome};
use boss_protocol::{AddDependencyInput, PauseReason, TaskStatus};

#[tokio::test]
async fn phone_pending_start_reuses_execution_even_after_item_blocks() {
    let (state, runtime, _dir) = setup_runtime_with_executor(ScriptedDirectMergeExecutor::new());
    let db = &state.work_db;
    let product = create_test_product_with_repo(db, "Pending", Some("https://github.com/test/repo"));
    let task = create_test_chore_manual(db, &product.id, "Start from phone");
    let caller = pair_ios_caller(&runtime);
    let before = runtime.list_pending_work(&product.id).await.unwrap();
    assert_eq!(before.groups[0].can_start_count, 1);
    let first = runtime.start_work_item(caller.clone(), &task.id).await.unwrap();
    assert_eq!(first.outcome, i32::from(StartWorkOutcome::Queued));
    assert!(!first.reason.is_empty());
    state.execution_coordinator.pause_dispatch(
        1,
        boss_engine_runtime::coordinator::DispatchPauseOrigin::Operator,
        PauseReason::new("Hold the queued fixture before the scheduler runs").unwrap(),
    );
    let after = runtime.list_pending_work(&product.id).await.unwrap();
    assert!(
        !after.groups.is_empty(),
        "queued item disappeared: {:?}",
        db.get_task_runtime(&task.id)
    );
    assert_eq!(after.groups[0].items[0].state(), PendingWorkState::Queued);
    assert_eq!(after.groups[0].can_start_count, 0);
    let retry = runtime.start_work_item(caller.clone(), &task.id).await.unwrap();
    assert_eq!(retry.execution_id, first.execution_id);
    assert_eq!(db.list_executions(Some(&task.id)).unwrap().len(), 1);
    let id = first.execution_id.unwrap();
    state.execution_coordinator.resume_dispatch();
    db.start_execution_run(&id, "worker", "repo", "lease", "workspace", "/tmp/phone-test")
        .unwrap();
    // Exercise the transaction's second check independently of the phone's
    // preflight: even a stale/dead worker must not turn this retry into recovery.
    let atomic_retry = db
        .request_execution_with_live_check(
            boss_protocol::RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .explicit_start(true)
                .never_restart(true)
                .build(),
            |_| false,
        )
        .unwrap();
    assert_eq!(atomic_retry.id, id);
    let running = runtime.start_work_item(caller.clone(), &task.id).await.unwrap();
    assert_eq!(running.outcome, i32::from(StartWorkOutcome::AlreadyStarted));
    state.bump_work_revision();
    assert!(runtime.list_pending_work(&product.id).await.unwrap().groups.is_empty());
    // Even a later blocked row is previously-started work, never a retry that
    // can mint another execution after a lost phone response.
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some(TaskStatus::Blocked.to_string()),
            blocked_reason: Some("Needs attention".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        runtime.start_work_item(caller, &task.id).await.unwrap().outcome,
        i32::from(StartWorkOutcome::AlreadyStarted)
    );
    assert_eq!(db.list_executions(Some(&task.id)).unwrap().len(), 1);
}

#[tokio::test]
async fn phone_pending_start_refuses_pause_prerequisites_and_human_work() {
    let (state, runtime, _dir) = setup_runtime_with_executor(ScriptedDirectMergeExecutor::new());
    let db = &state.work_db;
    let product = create_test_product_with_repo(db, "Pending", Some("https://github.com/test/repo"));
    let prerequisite = create_test_chore_manual(db, &product.id, "Finish the database migration");
    let task = create_test_chore_manual(db, &product.id, "Depends on migration");
    db.add_dependency(AddDependencyInput {
        dependent: task.id.clone(),
        prerequisite: prerequisite.id.clone(),
        relation: None,
    })
    .unwrap();
    let caller = pair_ios_caller(&runtime);
    let blocked = runtime.start_work_item(caller.clone(), &task.id).await.unwrap();
    assert_eq!(blocked.outcome, i32::from(StartWorkOutcome::Refused));
    assert!(!blocked.reason.is_empty());
    assert!(db.list_executions(Some(&task.id)).unwrap().is_empty());
    let list = runtime.list_pending_work(&product.id).await.unwrap();
    let item = list
        .groups
        .iter()
        .flat_map(|g| &g.items)
        .find(|i| i.id == task.id)
        .unwrap();
    assert!(item.reason.contains("database migration"), "{}", item.reason);
    db.update_work_item(
        &prerequisite.id,
        WorkItemPatch {
            human_driven: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        runtime
            .start_work_item(caller.clone(), &prerequisite.id)
            .await
            .unwrap()
            .outcome,
        i32::from(StartWorkOutcome::Refused)
    );
    let fresh = create_test_chore_manual(db, &product.id, "Paused start");
    state.execution_coordinator.pause_dispatch(
        1,
        boss_engine_runtime::coordinator::DispatchPauseOrigin::Operator,
        PauseReason::new("Maintenance window").unwrap(),
    );
    let paused = runtime.start_work_item(caller, &fresh.id).await.unwrap();
    assert_eq!(paused.outcome, i32::from(StartWorkOutcome::Refused));
    assert!(paused.reason.contains("Maintenance window"));
    assert!(db.list_executions(Some(&fresh.id)).unwrap().is_empty());
}
