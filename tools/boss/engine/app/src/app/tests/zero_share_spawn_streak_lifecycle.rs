use super::*;

async fn health_subscription(state: &Arc<ServerState>) -> Arc<SessionSink> {
    let sink = make_session_sink();
    state.topic_broker.register_session("lifecycle", sink.clone()).await;
    state
        .topic_broker
        .subscribe("lifecycle", &[TOPIC_ENGINE_HEALTH.to_owned()])
        .await;
    sink
}

#[tokio::test]
async fn bounced_pinned_failures_survive_unrelated_streak_changes() {
    for (status, kind) in [
        ("active", ExecutionKind::TaskImplementation),
        ("blocked", ExecutionKind::CiRemediation),
        ("in_review", ExecutionKind::ConflictResolution),
    ] {
        let (state, dir) = test_server_state();
        state
            .work_db
            .set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
            .unwrap();
        let product = create_test_product(&state.work_db).id;
        let item = create_test_chore_manual(&state.work_db, &product, "Pinned startup failure").id;
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = ?2, driver = ?3 WHERE id = ?1",
                rusqlite::params![item, status, DRIVER_SLUG_BEDROCK],
            )
            .unwrap();
        let sink = health_subscription(&state).await;
        let broadcaster = state.spawn_spawn_streak_health_broadcaster();
        let _ = next_pushed_health(&sink).await;
        let tracker = state.execution_coordinator.pre_start_streaks();
        for i in 0..2 {
            let latest = record_real_pre_start_failure(
                &state,
                &item,
                kind.clone(),
                DRIVER_SLUG_BEDROCK,
                "spawn failed",
                100 + i,
                dir.path(),
            );
            if status == "active" {
                let task = state.work_db.get_task_including_deleted(&item).unwrap().unwrap();
                assert_eq!(task.status, boss_protocol::TaskStatus::Todo);
                assert!(!task.autostart);
                assert_eq!(task.dispatch_failed_reason.as_deref(), Some("pane_spawn_failed"));
            }
            // A different driver's alert wakes the real reconciliation subscriber.
            for j in 0..2 {
                tracker.record_failure(
                    StreakKey::for_execution(Some(DRIVER_SLUG_CLAUDE), &ExecutionKind::TaskImplementation),
                    &format!("unrelated_{i}_{j}"),
                    "unrelated failure",
                    200 + j,
                );
            }
            loop {
                let report = next_pushed_health(&sink).await;
                if report
                    .spawn_failure_streaks
                    .iter()
                    .any(|a| a.driver == DRIVER_SLUG_CLAUDE && a.latest_execution_id == format!("unrelated_{i}_1"))
                {
                    break;
                }
            }
            assert_eq!(tracker.standard_latest_execution_id(DRIVER_SLUG_BEDROCK), Some(latest));
            if i == 1 {
                assert!(tracker.active_alerts().iter().any(|a| a.driver == DRIVER_SLUG_BEDROCK));
            }
            tracker.record_success(&StreakKey::for_execution(
                Some(DRIVER_SLUG_CLAUDE),
                &ExecutionKind::TaskImplementation,
            ));
        }
        broadcaster.abort();
    }
}

#[tokio::test]
async fn removing_product_pin_after_off_pushes_withdrawal() {
    let (state, _) = test_server_state();
    state
        .work_db
        .set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
        .unwrap();
    let product = create_test_product(&state.work_db).id;
    state
        .work_db
        .set_product_default_driver(&product, Some(DRIVER_SLUG_BEDROCK))
        .unwrap();
    let tracker = state.execution_coordinator.pre_start_streaks();
    for i in 0..2 {
        tracker.record_failure(
            StreakKey::for_execution(Some(DRIVER_SLUG_BEDROCK), &ExecutionKind::TaskImplementation),
            &format!("pinned_{i}"),
            "spawn failed",
            100 + i,
        );
    }
    let sink = health_subscription(&state).await;
    let broadcaster = state.spawn_driver_availability_broadcaster();
    let initial = next_pushed_health(&sink).await;
    assert!(
        initial
            .spawn_failure_streaks
            .iter()
            .any(|a| a.driver == DRIVER_SLUG_BEDROCK)
    );
    state.work_db.set_product_default_driver(&product, None).unwrap();
    let cleared = next_pushed_health(&sink).await;
    assert!(cleared.spawn_failure_streaks.is_empty());
    assert!(tracker.standard_latest_execution_id(DRIVER_SLUG_BEDROCK).is_none());
    broadcaster.abort();
}

#[tokio::test]
async fn repeated_exact_split_rechecks_removed_pin() {
    let (state, _) = test_server_state();
    let split = DriverTrafficSplit::new(0, 100, 0, 0);
    state.work_db.set_driver_traffic_split(split).unwrap();
    let product = create_test_product(&state.work_db).id;
    state
        .work_db
        .set_product_default_driver(&product, Some(DRIVER_SLUG_BEDROCK))
        .unwrap();
    let tracker = state.execution_coordinator.pre_start_streaks();
    for i in 0..2 {
        tracker.record_failure(
            StreakKey::for_execution(Some(DRIVER_SLUG_BEDROCK), &ExecutionKind::TaskImplementation),
            &format!("split_{i}"),
            "spawn failed",
            100 + i,
        );
    }
    for clear_pin in [false, true] {
        if clear_pin {
            state.work_db.set_product_default_driver(&product, None).unwrap();
        }
        let caller = make_session_sink();
        crate::app::engine_meta::handle_set_driver_traffic_split(
            dispatch(&state, caller.clone(), "same-split"),
            FrontendRequest::SetDriverTrafficSplit { split },
        )
        .await;
        let _ = next_event(&caller, Some("same-split")).await;
        assert_eq!(tracker.active_alerts().is_empty(), clear_pin);
    }
}

#[tokio::test]
async fn removing_pinned_task_path_after_off_pushes_withdrawal() {
    for removal in ["finish", "delete", "unpin"] {
        let (state, dir) = test_server_state();
        state
            .work_db
            .set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
            .unwrap();
        let product = create_test_product(&state.work_db).id;
        let item = create_test_chore_manual(&state.work_db, &product, "Pinned task").id;
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET driver = ?2 WHERE id = ?1",
                rusqlite::params![item, DRIVER_SLUG_BEDROCK],
            )
            .unwrap();
        for i in 0..2 {
            record_real_pre_start_failure(
                &state,
                &item,
                ExecutionKind::TaskImplementation,
                DRIVER_SLUG_BEDROCK,
                "spawn failed",
                100 + i,
                dir.path(),
            );
        }
        let sink = health_subscription(&state).await;
        let broadcaster = state.spawn_driver_availability_broadcaster();
        let initial = next_pushed_health(&sink).await;
        assert!(!initial.spawn_failure_streaks.is_empty());
        match removal {
            "delete" => {
                state.work_db.delete_work_item(&item).unwrap();
            }
            "unpin" => {
                state
                    .work_db
                    .update_work_item(&item, boss_protocol::WorkItemPatch::builder().driver("").build())
                    .unwrap();
            }
            _ => {
                state
                    .work_db
                    .update_work_item(&item, boss_protocol::WorkItemPatch::builder().status("done").build())
                    .unwrap();
            }
        }
        let cleared = next_pushed_health(&sink).await;
        assert!(cleared.spawn_failure_streaks.is_empty());
        broadcaster.abort();
    }
}

#[tokio::test]
async fn disabling_route_trial_after_off_withdraws_alert() {
    let (state, _) = test_server_state();
    state
        .work_db
        .set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
        .unwrap();
    state
        .feature_flags
        .set(boss_feature_flags::BEDROCK_OPENCODE_ACP_FLAG, true)
        .unwrap();
    state
        .feature_flags
        .set(boss_feature_flags::BEDROCK_OPENCODE_TRIAL_5PCT_FLAG, true)
        .unwrap();
    let tracker = state.execution_coordinator.pre_start_streaks();
    for i in 0..2 {
        tracker.record_failure(
            StreakKey::for_execution(Some(DRIVER_SLUG_BEDROCK), &ExecutionKind::TaskImplementation),
            &format!("trial_{i}"),
            "spawn failed",
            100 + i,
        );
    }
    assert!(!state.withdraw_disabled_traffic_pre_start_streaks());
    assert!(!tracker.active_alerts().is_empty());
    let caller = make_session_sink();
    crate::app::engine_meta::handle_set_feature_flag(
        dispatch(&state, caller.clone(), "trial-disabled"),
        FrontendRequest::SetFeatureFlag {
            name: boss_feature_flags::BEDROCK_OPENCODE_TRIAL_5PCT_FLAG.to_owned(),
            enabled: false,
            source: None,
        },
    )
    .await;
    let _ = next_event(&caller, Some("trial-disabled")).await;
    assert!(tracker.active_alerts().is_empty());
}

#[tokio::test]
async fn blocking_dialog_failure_without_bounce_keeps_pinned_path_live() {
    let (state, dir) = test_server_state();
    state
        .work_db
        .set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
        .unwrap();
    let product = create_test_product(&state.work_db).id;
    let item = create_test_chore_manual(&state.work_db, &product, "Pinned dialog failure").id;
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'active', driver = ?2 WHERE id = ?1",
            rusqlite::params![item, DRIVER_SLUG_BEDROCK],
        )
        .unwrap();
    for i in 0..2 {
        let execution = state
            .work_db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&item)
                    .kind(ExecutionKind::TaskImplementation)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let (_, run) = state
            .work_db
            .start_execution_run(
                &execution.id,
                "worker-1",
                "repo",
                "lease",
                "workspace",
                dir.path().to_str().unwrap(),
            )
            .unwrap();
        state.execution_coordinator.pre_start_streaks().record_failure(
            StreakKey::for_execution(Some(DRIVER_SLUG_BEDROCK), &ExecutionKind::TaskImplementation),
            &execution.id,
            "blocking dialog",
            100 + i,
        );
        state
            .work_db
            .finish_execution_run(
                FinishExecutionRunInput::builder()
                    .execution_id(&execution.id)
                    .run_id(&run.id)
                    .execution_status(ExecutionStatus::Failed)
                    .run_status("failed")
                    .error_text("blocking dialog")
                    .launch_failed(true)
                    .increment_pre_start_failure_count(true)
                    .record_last_error(true)
                    .worker_failure_basis(boss_protocol::WorkerFailureBasis::BlockingDialogOnScreen)
                    .build(),
            )
            .unwrap();
    }
    let task = state.work_db.get_task_including_deleted(&item).unwrap().unwrap();
    assert_eq!(task.status, boss_protocol::TaskStatus::Blocked);
    assert!(task.dispatch_failed_reason.is_none());
    let tracker = state.execution_coordinator.pre_start_streaks();
    assert_eq!(tracker.active_alerts().len(), 1);
    assert!(!state.withdraw_disabled_traffic_pre_start_streaks());
    assert_eq!(tracker.active_alerts().len(), 1);
}

#[tokio::test]
async fn superseded_or_reviewer_only_spawn_failures_withdraw_off_driver_alert() {
    for case in ["superseded_standard", "reviewer_only"] {
        let (state, dir) = test_server_state();
        state
            .work_db
            .set_driver_traffic_split(DriverTrafficSplit::new(0, 100, 0, 0))
            .unwrap();
        let product = create_test_product(&state.work_db).id;
        let item = create_test_chore_manual(&state.work_db, &product, format!("Pinned {case}")).id;
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', driver = ?2, dispatch_failed_reason = NULL WHERE id = ?1",
                rusqlite::params![item, DRIVER_SLUG_BEDROCK],
            )
            .unwrap();

        let failed_kind = match case {
            "superseded_standard" => ExecutionKind::TaskImplementation,
            _ => ExecutionKind::PrReview,
        };
        let failed_exec = state
            .work_db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&item)
                    .kind(failed_kind)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let (_, run) = state
            .work_db
            .start_execution_run(
                &failed_exec.id,
                "worker-1",
                "repo",
                "lease",
                "workspace",
                dir.path().to_str().unwrap(),
            )
            .unwrap();
        state
            .work_db
            .finish_execution_run(
                FinishExecutionRunInput::builder()
                    .execution_id(&failed_exec.id)
                    .run_id(&run.id)
                    .execution_status(ExecutionStatus::Failed)
                    .run_status("failed")
                    .error_text("spawn failed")
                    .launch_failed(true)
                    .increment_pre_start_failure_count(true)
                    .record_last_error(true)
                    .build(),
            )
            .unwrap();

        if case == "superseded_standard" {
            let succeeded = state
                .work_db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&item)
                        .kind(ExecutionKind::TaskImplementation)
                        .status(ExecutionStatus::Completed)
                        .build(),
                )
                .unwrap();
            assert_eq!(succeeded.status, ExecutionStatus::Completed);
        }

        let tracker = state.execution_coordinator.pre_start_streaks();
        for i in 0..2 {
            tracker.record_failure(
                StreakKey::for_execution(Some(DRIVER_SLUG_BEDROCK), &ExecutionKind::TaskImplementation),
                &format!("{case}_{i}"),
                "spawn failed",
                100 + i,
            );
        }
        assert_eq!(tracker.active_alerts().len(), 1, "{case}");
        assert!(state.withdraw_disabled_traffic_pre_start_streaks(), "{case}");
        assert!(tracker.active_alerts().is_empty(), "{case}");
    }
}
