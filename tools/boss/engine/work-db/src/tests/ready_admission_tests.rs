use super::*;

fn fixture(label: &str) -> (WorkDb, Task, WorkExecution) {
    let db = WorkDb::open(temp_db_path(label)).unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, product.id, "Queued work");
    let execution = db
        .request_execution(RequestExecutionInput::builder().work_item_id(&task.id).build())
        .unwrap();
    assert!(db.list_ready_executions().unwrap().iter().any(|e| e.id == execution.id));
    (db, task, execution)
}

fn assert_held(db: &WorkDb, execution: &WorkExecution) {
    assert!(db.list_ready_executions().unwrap().iter().all(|e| e.id != execution.id));
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    assert!(
        db.start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
            .is_err()
    );
    assert!(db.get_execution(&execution.id).unwrap().started_at.is_none());
}

#[test]
fn disabling_autostart_holds_ready_and_claimed_executions() {
    for claimed in [false, true] {
        let (db, task, execution) = fixture("autostart-admission");
        if claimed {
            assert_eq!(
                db.claim_execution_for_dispatch(&execution.id).unwrap(),
                DispatchClaimOutcome::Won
            );
        }
        db.update_work_item(&task.id, WorkItemPatch::builder().autostart(false).build())
            .unwrap();
        assert_held(&db, &execution);
        assert_eq!(db.get_execution(&execution.id).unwrap().pre_start_failure_count, 0);
        assert_eq!(db.get_execution(&execution.id).unwrap().status, ExecutionStatus::Ready);
        db.update_work_item(&task.id, WorkItemPatch::builder().autostart(true).build())
            .unwrap();
        assert_eq!(
            db.claim_execution_for_dispatch(&execution.id).unwrap(),
            DispatchClaimOutcome::Won
        );
    }
}

#[test]
fn an_item_created_without_autostart_cannot_admit_a_precreated_execution() {
    let db = WorkDb::open(temp_db_path("manual-admission")).unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore_manual(&db, product.id, "Manual work");
    let execution = create_ready_chore_execution(&db, &task.id);
    assert_held(&db, &execution);
}

#[test]
fn backlog_move_cancels_every_pending_execution_and_prevents_remint() {
    let (db, task, first) = fixture("backlog-admission");
    db.update_work_item(&task.id, WorkItemPatch::builder().status("active").build())
        .unwrap();
    db.claim_execution_for_dispatch(&first.id).unwrap();
    let mut executions = vec![first];
    for status in [
        ExecutionStatus::Ready,
        ExecutionStatus::Queued,
        ExecutionStatus::WaitingDependency,
    ] {
        executions.push(
            db.create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&task.id)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(status)
                    .build(),
            )
            .unwrap(),
        );
    }
    db.update_work_item(&task.id, WorkItemPatch::builder().status("todo").build())
        .unwrap();
    for execution in executions {
        assert_eq!(
            db.get_execution(&execution.id).unwrap().status,
            ExecutionStatus::Cancelled
        );
        assert_held(&db, &execution);
    }
    assert!(
        db.reconcile_product_executions(&task.product_id)
            .unwrap()
            .created
            .is_empty()
    );
    let late = create_ready_chore_execution(&db, &task.id);
    assert_held(&db, &late);
}

#[test]
fn parking_holds_a_claimed_execution_and_a_late_ready_row() {
    let (db, task, claimed) = fixture("park-admission");
    db.claim_execution_for_dispatch(&claimed.id).unwrap();
    db.park_work_item_as_actor(&task.id, true, Some("Later"), "human")
        .unwrap();
    assert_held(&db, &claimed);
    let late = create_ready_chore_execution(&db, &task.id);
    assert_held(&db, &late);
}

#[test]
fn explicit_start_admits_manual_work_but_a_later_pause_revokes_it() {
    let (db, task, execution) = fixture("explicit-admission");
    db.update_work_item(&task.id, WorkItemPatch::builder().autostart(false).build())
        .unwrap();
    let start = || {
        db.request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .explicit_start(true)
                .build(),
        )
        .unwrap()
    };
    assert_eq!(start().id, execution.id);
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    db.release_dispatch_claim(&execution.id).unwrap();
    db.update_work_item(&task.id, WorkItemPatch::builder().autostart(false).build())
        .unwrap();
    assert_held(&db, &execution);
    start();
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    assert_eq!(
        db.start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
            .unwrap()
            .0
            .status,
        ExecutionStatus::Running
    );
}

#[test]
fn an_automatic_run_can_retry_after_consuming_single_shot_autostart() {
    let (db, task, execution) = fixture("retry-admission");
    let (_, run) = db
        .start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    assert!(!query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap().autostart);
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&execution.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::Ready)
            .run_status("failed")
            .build(),
    )
    .unwrap();
    assert!(db.list_ready_executions().unwrap().iter().any(|e| e.id == execution.id));
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    db.start_execution_run(&execution.id, "retry-worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
}

#[test]
fn crash_recovery_retains_admission_but_a_pause_revokes_it() {
    for mark_orphaned_first in [false, true] {
        for pause_before_recovery in [false, true] {
            let (db, task, execution) = fixture("recovery-admission");
            db.start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
                .unwrap();
            if mark_orphaned_first {
                db.mark_execution_orphaned(&execution.id, "worker exited").unwrap();
            }
            let pause = || {
                db.update_work_item(&task.id, WorkItemPatch::builder().autostart(false).build())
                    .unwrap();
            };
            if pause_before_recovery {
                pause();
            }
            let replacement = db
                .request_execution_with_live_check(
                    RequestExecutionInput::builder().work_item_id(&task.id).build(),
                    |_| false,
                )
                .unwrap();
            assert_ne!(replacement.id, execution.id);
            if !pause_before_recovery {
                assert_eq!(
                    db.claim_execution_for_dispatch(&replacement.id).unwrap(),
                    DispatchClaimOutcome::Won
                );
                pause();
            }
            assert_held(&db, &replacement);
        }
    }
}

#[test]
fn parking_during_progression_setup_holds_the_run() {
    let (db, task, _) = fixture("progression-park-admission");
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task.id)
                .kind(ExecutionKind::Progression)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.claim_execution_for_dispatch(&execution.id).unwrap();
    db.park_work_item_as_actor(&task.id, true, Some("Later"), "human")
        .unwrap();
    let error = db
        .start_progression_run_on_local_host(&execution.id, "worker", "/tmp/scratch", true)
        .unwrap_err();
    assert!(error.is::<WorkItemDispatchHold>());
    assert_eq!(db.get_execution(&execution.id).unwrap().status, ExecutionStatus::Ready);
    assert!(!db.has_run_row_for_execution(&execution.id).unwrap());
}

#[test]
fn upgrading_grants_continuation_only_to_executions_that_already_started() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade-admission.db");
    let db = WorkDb::open(path.clone()).unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "Recover after upgrade");
    let started = create_ready_chore_execution(&db, &task.id);
    let (_, run) = db
        .start_execution_run(&started.id, "worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&started.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::Ready)
            .run_status("failed")
            .build(),
    )
    .unwrap();
    let pending = create_ready_chore_execution(&db, &task.id);
    db.connect()
        .unwrap()
        .execute_batch(
            "ALTER TABLE work_executions DROP COLUMN continuation_admitted;
             DELETE FROM schema_migrations WHERE id = '20261212_0118_execution_continuation_admission';",
        )
        .unwrap();
    drop(db);
    let db = WorkDb::open(path).unwrap();
    assert_eq!(
        db.claim_execution_for_dispatch(&started.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    assert_held(&db, &pending);
}

#[test]
fn provider_limit_and_transient_resume_retain_admission_until_paused() {
    for is_provider_limit in [false, true] {
        let (db, task, execution) = fixture("resume-admission");
        db.set_driver_traffic_split(boss_protocol::DriverTrafficSplit::new(50, 50, 0, 0))
            .unwrap();
        db.start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let successor = if is_provider_limit {
            let signal = boss_engine_driver::ProviderLimitSignal {
                kind: boss_engine_driver::ProviderLimitKind::QuotaExhausted,
                provider_message: "usage limit reached".into(),
                reset_epoch_s: Some(now + 3600),
                retry_after_secs: None,
            };
            match db
                .requeue_provider_limit(&execution.id, "claude", &signal, now, "quota exhausted")
                .unwrap()
            {
                ProviderLimitRequeue::Requeued(exec) => *exec,
                other => panic!("expected requeued successor, got {other:?}"),
            }
        } else {
            db.request_resume_execution(&execution.id, 1, now - 1, "transient crash")
                .unwrap()
                .expect("expected resumed successor")
        };
        assert!(db.list_ready_executions().unwrap().iter().any(|e| e.id == successor.id));
        assert_eq!(
            db.claim_execution_for_dispatch(&successor.id).unwrap(),
            DispatchClaimOutcome::Won
        );
        db.update_work_item(&task.id, WorkItemPatch::builder().autostart(false).build())
            .unwrap();
        assert_held(&db, &successor);
    }
}

#[test]
fn effort_escalation_release_retains_admission_unless_paused_mid_run() {
    let (db, _task, execution) = fixture("effort-escalation-admitted");
    db.start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    let release = db
        .release_execution_for_effort_escalation(&execution.id, "escalated to large")
        .unwrap()
        .unwrap();
    let successor = release.successor_execution.expect("admitted run queues a successor");
    assert!(
        !query_task(&db.connect().unwrap(), &_task.id)
            .unwrap()
            .unwrap()
            .autostart,
        "effort escalation release must carry continuation admission without re-enabling tasks.autostart"
    );
    assert!(db.list_ready_executions().unwrap().iter().any(|e| e.id == successor.id));
    assert_eq!(
        db.claim_execution_for_dispatch(&successor.id).unwrap(),
        DispatchClaimOutcome::Won
    );

    let (db_paused, paused_task, paused_exec) = fixture("effort-escalation-paused");
    db_paused
        .start_execution_run(&paused_exec.id, "worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    db_paused
        .update_work_item(&paused_task.id, WorkItemPatch::builder().autostart(false).build())
        .unwrap();
    let paused_release = db_paused
        .release_execution_for_effort_escalation(&paused_exec.id, "escalated after pause")
        .unwrap()
        .unwrap();
    assert!(paused_release.successor_execution.is_none());
}

#[test]
fn backlog_move_on_queued_todo_item_clears_autostart_and_cancels_pending() {
    let (db, task, execution) = fixture("backlog-from-queued-todo");
    assert_eq!(task.status, TaskStatus::Todo);
    db.update_work_item(&task.id, WorkItemPatch::builder().status("todo").build())
        .unwrap();
    let updated = query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap();
    assert!(!updated.autostart);
    assert_eq!(
        db.get_execution(&execution.id).unwrap().status,
        ExecutionStatus::Cancelled
    );
    assert_held(&db, &execution);
}

#[test]
fn failed_predecessor_on_active_item_carries_continuation_admission_through_redispatch() {
    for pause_before_redispatch in [false, true] {
        let (db, task, execution) = fixture("failed-predecessor-retry");
        let (_, run) = db
            .start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
        assert!(!query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap().autostart);
        db.finish_execution_run(
            FinishExecutionRunInput::builder()
                .execution_id(&execution.id)
                .run_id(&run.id)
                .execution_status(ExecutionStatus::Failed)
                .run_status("failed")
                .build(),
        )
        .unwrap();
        assert_eq!(
            query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap().status,
            TaskStatus::Active
        );
        if pause_before_redispatch {
            db.update_work_item(&task.id, WorkItemPatch::builder().autostart(false).build())
                .unwrap();
        }
        let replacement = db
            .request_execution_with_live_check(RequestExecutionInput::builder().work_item_id(&task.id).build(), |_| {
                false
            })
            .unwrap();
        assert_ne!(replacement.id, execution.id);
        if pause_before_redispatch {
            assert_held(&db, &replacement);
        } else {
            assert!(
                db.list_ready_executions()
                    .unwrap()
                    .iter()
                    .any(|e| e.id == replacement.id)
            );
            assert_eq!(
                db.claim_execution_for_dispatch(&replacement.id).unwrap(),
                DispatchClaimOutcome::Won
            );
            assert_eq!(
                db.start_execution_run(&replacement.id, "retry-worker", "repo", "lease", "ws", "/tmp/ws")
                    .unwrap()
                    .0
                    .status,
                ExecutionStatus::Running
            );
        }
    }
}

#[test]
fn pause_while_running_revokes_explicit_start_grant_after_in_place_requeue() {
    let db = WorkDb::open(temp_db_path("pause-running-requeue")).unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore_manual(&db, product.id, "Manual explicit start");
    let execution = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .explicit_start(true)
                .build(),
        )
        .unwrap();
    db.start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    db.update_work_item(&task.id, WorkItemPatch::builder().autostart(false).build())
        .unwrap();
    let owner_started_at: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT owner_started_at FROM work_executions WHERE id = ?1",
            [&execution.id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        owner_started_at.is_some(),
        "historical owner_started_at provenance must survive a pause"
    );
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let wait = crate::DriverAllocationWait {
        drivers: vec!["claude".to_owned()],
        until_epoch_s: now - 1,
        split: None,
        credentials: false,
        admission: None,
        kiro_concurrency: false,
    };
    db.defer_provider_launch(&execution.id, &wait).unwrap();
    assert_eq!(db.get_execution(&execution.id).unwrap().status, ExecutionStatus::Ready);
    assert_held(&db, &execution);
}

#[test]
fn refused_or_rolled_back_forced_and_board_launches_leave_row_held() {
    let db = WorkDb::open(temp_db_path("refused-forced-and-board")).unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore_manual(&db, product.id, "Manual work");

    let owner_started_at = |db: &WorkDb, id: &str| -> Option<String> {
        db.connect()
            .unwrap()
            .query_row(
                "SELECT owner_started_at FROM work_executions WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    };

    // 1. Forced CLI launch rejected because the item is parked.
    db.park_work_item_as_actor(&task.id, true, Some("Later"), "human")
        .unwrap();
    let execution = create_ready_chore_execution(&db, &task.id);
    let (outcome, snapshot) = db.claim_execution_for_forced_dispatch(&execution.id).unwrap();
    assert_eq!(outcome, DispatchClaimOutcome::Rejected);
    assert!(snapshot.is_none());
    db.park_work_item_as_actor(&task.id, false, None, "human").unwrap();
    assert_eq!(owner_started_at(&db, &execution.id), None);
    assert_held(&db, &execution);

    // 2. Forced CLI launch wins claim, then reservation fails and rolls back.
    let (outcome, snapshot) = db.claim_execution_for_forced_dispatch(&execution.id).unwrap();
    assert_eq!(outcome, DispatchClaimOutcome::Won);
    let snapshot = snapshot.expect("won forced claim must return stamp snapshot");
    assert!(db.release_forced_dispatch_claim(&execution.id, &snapshot).unwrap());
    assert_eq!(owner_started_at(&db, &execution.id), None);
    assert_held(&db, &execution);

    // 3. Board prepare wins claim, then rolls back on refusal.
    let prepared = db
        .prepare_board_execution(
            RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .explicit_start(true)
                .build(),
            |_| false,
        )
        .unwrap();
    assert!(prepared.claimed);
    assert_eq!(prepared.execution.id, execution.id);
    assert!(
        db.rollback_board_execution(&execution.id, prepared.rollback.unwrap(), "paused")
            .unwrap()
    );
    assert_eq!(owner_started_at(&db, &execution.id), None);
    assert_held(&db, &execution);

    // 4. Board prepare rejected by a provider hold (`!claimed`) does not leave a stamp.
    let future = boss_engine_utils::epoch_time::now_epoch_secs() + 3600;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions
             SET dispatch_not_before = ?2,
                 dispatch_not_before_source = ?3
             WHERE id = ?1",
            params![
                execution.id,
                future.to_string(),
                boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_PROVIDER_RATE_LIMIT,
            ],
        )
        .unwrap();
    let prepared = db
        .prepare_board_execution(
            RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .explicit_start(true)
                .build(),
            |_| false,
        )
        .unwrap();
    assert!(!prepared.claimed);
    assert_eq!(prepared.execution.id, execution.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions
             SET dispatch_not_before = NULL, dispatch_not_before_source = NULL
             WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    assert_eq!(owner_started_at(&db, &execution.id), None);
    assert_held(&db, &execution);

    // 5. Intentional queue-for-next-slot board path keeps its admission grant.
    let prepared = db
        .prepare_board_execution(
            RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .explicit_start(true)
                .build(),
            |_| false,
        )
        .unwrap();
    assert!(prepared.claimed);
    assert_eq!(prepared.execution.id, execution.id);
    db.queue_board_launch(
        RequestExecutionInput::builder()
            .work_item_id(&task.id)
            .explicit_start(true)
            .force(true)
            .build(),
        &execution.id,
        boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_EXPLICIT_START_QUEUED,
    )
    .unwrap();
    assert!(owner_started_at(&db, &execution.id).is_some());
    assert!(db.list_ready_executions().unwrap().iter().any(|e| e.id == execution.id));
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    );
}

#[test]
fn preemption_requeue_carries_continuation_without_rearming_autostart() {
    let (db, task, execution) = fixture("preemption-requeue-continuation");
    db.start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    assert!(!query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap().autostart);
    // Matches `requeue_preempted_automation`: cancels the running execution
    // while leaving the work item `active`.
    db.cancel_running_execution(&execution.id).unwrap();
    let replacement = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .audit_basis("preemption_requeue")
                .build(),
        )
        .unwrap();
    assert!(
        !query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap().autostart,
        "preemption requeue must scope admission to the successor instead of re-enabling tasks.autostart"
    );
    assert!(
        db.list_ready_executions()
            .unwrap()
            .iter()
            .any(|e| e.id == replacement.id)
    );
    assert_eq!(
        db.claim_execution_for_dispatch(&replacement.id).unwrap(),
        DispatchClaimOutcome::Won
    );

    // If the task is no longer active (e.g. demoted to Backlog), preemption
    // requeue must not admit the replacement.
    let (db_inactive, inactive_task, inactive_exec) = fixture("preemption-requeue-inactive");
    db_inactive
        .start_execution_run(&inactive_exec.id, "worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    db_inactive
        .cancel_execution_with(
            &inactive_exec.id,
            CancelExecutionOpts {
                reason: Some("stopped".into()),
                queued_only: false,
                record_failure_reason: false,
            },
        )
        .unwrap();
    assert_eq!(
        query_task(&db_inactive.connect().unwrap(), &inactive_task.id)
            .unwrap()
            .unwrap()
            .status,
        TaskStatus::Todo
    );
    let inactive_replacement = db_inactive
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&inactive_task.id)
                .audit_basis("preemption_requeue")
                .build(),
        )
        .unwrap();
    assert_held(&db_inactive, &inactive_replacement);
}

#[tokio::test]
async fn holding_unadmitted_execution_clears_transient_wait_and_skips_spurious_event() {
    let (db, task, execution) = fixture("hold-clears-wait-reason");
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Won
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions
             SET dispatch_wait_reason = 'preparing_workspace', dispatch_wait_since = '100'
             WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
    db.update_work_item(&task.id, WorkItemPatch::builder().autostart(false).build())
        .unwrap();

    let mut rx = db.event_bus().subscribe(boss_event_bus::TopicFilter::kind(
        boss_event_bus::EventKind::ExecutionStatusChanged,
    ));
    let err = db
        .start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap_err();
    assert!(err.is::<WorkItemDispatchHold>());
    let held = db.get_execution(&execution.id).unwrap();
    assert_eq!(held.status, ExecutionStatus::Ready);
    assert_eq!(held.dispatch_wait_reason, None);
    assert_eq!(held.dispatch_wait_since, None);
    let event = tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv())
        .await
        .expect("claimed -> ready hold must emit ExecutionStatusChanged")
        .expect("event bus open");
    assert!(
        matches!(
            event,
            boss_event_bus::Event::ExecutionStatusChanged { ref execution_id, .. } if execution_id == &execution.id
        ),
        "unexpected event: {event:?}"
    );

    // Repeating claim on the already-ready unadmitted row must not emit a spurious status event.
    assert_eq!(
        db.claim_execution_for_dispatch(&execution.id).unwrap(),
        DispatchClaimOutcome::Rejected
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv())
            .await
            .is_err(),
        "no-op hold on an already-ready row must not emit ExecutionStatusChanged"
    );
}

#[test]
fn marking_human_driven_revokes_existing_admission_markers() {
    let db = WorkDb::open(temp_db_path("human-driven-revokes")).unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore_manual(&db, product.id, "Manual work");
    let execution = db
        .request_execution(
            RequestExecutionInput::builder()
                .work_item_id(&task.id)
                .explicit_start(true)
                .build(),
        )
        .unwrap();
    assert!(db.list_ready_executions().unwrap().iter().any(|e| e.id == execution.id));
    db.update_work_item(&task.id, WorkItemPatch::builder().human_driven(true).build())
        .unwrap();
    assert_held(&db, &execution);
}

#[test]
fn background_coordinator_restart_after_stop_admits_with_autostart_off_and_is_revocable() {
    let (db, task, execution) = fixture("bg-coordinator-stop-restart");
    db.start_execution_run(&execution.id, "worker", "repo", "lease", "ws", "/tmp/ws")
        .unwrap();
    let run_id: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT id FROM work_runs WHERE execution_id = ?1",
            [&execution.id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap().autostart);

    db.enqueue_gatekeeper_live_signal(
        &execution.id,
        boss_protocol::GatekeeperTriggerKind::LiveBlocked,
        "stuck",
    )
    .unwrap();
    let event = db.get_active_gatekeeper_event_for_item(&task.id).unwrap().unwrap();
    db.mark_gatekeeper_event_evaluating(&event.id, Some("session"))
        .unwrap()
        .unwrap();
    let binding = crate::gatekeeper_guard::GatekeeperBinding {
        event_id: event.id,
        spawn_token: "session".into(),
    };

    // Stop the live run via the background coordinator; this demotes the task
    // from `active` to `todo` while `autostart` remains 0.
    db.apply_gatekeeper_mutation(&binding, boss_protocol::FrontendRequest::StopRun { run_id }, |_| true)
        .unwrap();
    let stopped_task = query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap();
    assert_eq!(stopped_task.status, TaskStatus::Todo);
    assert!(!stopped_task.autostart);

    // Restarting via the background coordinator must admit the new ready row
    // without stamping `owner_started_at` or re-arming `tasks.autostart`.
    let restart = db
        .apply_gatekeeper_mutation(
            &binding,
            boss_protocol::FrontendRequest::RequestExecution {
                input: RequestExecutionInput::builder().work_item_id(&task.id).build(),
            },
            |_| false,
        )
        .unwrap();
    let boss_protocol::FrontendEvent::ExecutionRequested { execution: restarted } = restart.response else {
        panic!("expected ExecutionRequested");
    };
    assert_eq!(restarted.status, ExecutionStatus::Ready);
    let restarted_owner_started: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT owner_started_at FROM work_executions WHERE id = ?1",
            [&restarted.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(restarted_owner_started, None);
    assert!(!query_task(&db.connect().unwrap(), &task.id).unwrap().unwrap().autostart);
    assert!(
        db.list_ready_executions().unwrap().iter().any(|e| e.id == restarted.id),
        "restarted execution must be admitted for dispatch"
    );

    // Owner revocation (e.g. pausing autostart or marking human_driven) must
    // still revoke that execution-level grant.
    db.update_work_item(&task.id, WorkItemPatch::builder().autostart(false).build())
        .unwrap();
    assert_held(&db, &restarted);
}
