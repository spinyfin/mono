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
